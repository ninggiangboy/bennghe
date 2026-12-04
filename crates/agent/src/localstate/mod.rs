// SPDX-License-Identifier: AGPL-3.0-only
//! What survives a restart and an outage: the outbox and the last desired state (`redb`).
//!
//! The outbox has a size limit. When it is full, metrics go first, then the oldest log output
//! (each job keeps its tail). Job results and events are never dropped.
use std::{collections::HashSet, path::Path};

use bn_proto::agent::{AgentEvent, Envelope, JobLog, JobResult, Metrics, envelope::Payload};
use prost::Message;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

pub const DEFAULT_OUTBOX_LIMIT: u64 = 256 * 1024 * 1024;
/// redb defaults to a 1 GiB cache, far beyond the agent's memory budget.
const CACHE_BYTES: usize = 512 * 1024;

const OUTBOX: TableDefinition<(u8, u64), &[u8]> = TableDefinition::new("outbox");
const ITEMS: TableDefinition<&str, (u8, u64)> = TableDefinition::new("outbox_items");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");

const NEXT_SEQ: &str = "next_seq";
const BYTES: &str = "outbox_bytes";
const APPLIED: &str = "applied";
const DESIRED: &str = "desired";

/// Priority classes; lower classes are delivered first and dropped last.
const KEEP: u8 = 0;
const LOG: u8 = 1;
const METRIC: u8 = 2;

pub type Key = (u8, u64);

/// Something the control plane has to acknowledge.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Result(JobResult),
    Event(AgentEvent),
    Log(JobLog),
    Metrics(Metrics),
}

impl Item {
    fn class(&self) -> u8 {
        match self {
            Item::Result(_) | Item::Event(_) => KEEP,
            Item::Log(_) => LOG,
            Item::Metrics(_) => METRIC,
        }
    }

    fn into_payload(self) -> (String, Payload) {
        match self {
            Item::Result(r) => (r.item_id.clone(), Payload::JobResult(r)),
            Item::Event(e) => (e.item_id.clone(), Payload::Event(e)),
            Item::Log(l) => (l.item_id.clone(), Payload::JobLog(l)),
            Item::Metrics(m) => (m.item_id.clone(), Payload::Metrics(m)),
        }
    }
}

fn encode(payload: Payload) -> Vec<u8> {
    Envelope { id: 0, correlation_id: 0, payload: Some(payload) }.encode_to_vec()
}

fn decode(bytes: &[u8]) -> Option<Payload> {
    Envelope::decode(bytes).ok().and_then(|e| e.payload)
}

fn item_id(payload: &Payload) -> Option<&str> {
    match payload {
        Payload::JobResult(r) => Some(&r.item_id),
        Payload::Event(e) => Some(&e.item_id),
        Payload::JobLog(l) => Some(&l.item_id),
        Payload::Metrics(m) => Some(&m.item_id),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Applied {
    pub epoch: String,
    pub revision: u64,
    /// No deletions until the control plane confirms the current epoch.
    pub holding: bool,
    /// Epochs this node has moved on from. A state from one of them is a replay.
    #[serde(default)]
    pub retired: Vec<String>,
}

pub struct Store {
    db: Database,
    limit: u64,
}

fn read_u64(table: &impl ReadableTable<&'static str, &'static [u8]>, key: &str) -> Result<u64, redb::Error> {
    Ok(table.get(key)?.and_then(|v| v.value().try_into().ok().map(u64::from_be_bytes)).unwrap_or(0))
}

impl Store {
    pub fn open(path: &Path, limit: u64) -> anyhow::Result<Self> {
        let db = Database::builder().set_cache_size(CACHE_BYTES).create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(OUTBOX)?;
        tx.open_table(ITEMS)?;
        tx.open_table(META)?;
        tx.commit()?;
        Ok(Self { db, limit })
    }

    /// Adds an item and then trims the outbox to its limit.
    pub fn push(&self, mut item: Item) -> Result<(), redb::Error> {
        // One chunk may not take the whole outbox, nor be larger than the control plane accepts
        // (an item that can never be delivered would stay for ever): keep its tail.
        if let Item::Log(log) = &mut item {
            let cap = usize::try_from(self.limit / 2).unwrap_or(usize::MAX).min(bn_proto::MAX_AGENT_FRAME_BYTES / 2);
            if log.data.len() > cap {
                log.data.drain(..log.data.len() - cap);
                log.truncated = true;
            }
        }
        let class = item.class();
        let (id, payload) = item.into_payload();
        let bytes = encode(payload);
        let tx = self.db.begin_write()?;
        {
            let mut outbox = tx.open_table(OUTBOX)?;
            let mut items = tx.open_table(ITEMS)?;
            let mut meta = tx.open_table(META)?;
            let seq = read_u64(&meta, NEXT_SEQ)?;
            let mut total = read_u64(&meta, BYTES)? + bytes.len() as u64;
            outbox.insert((class, seq), bytes.as_slice())?;
            items.insert(id.as_str(), (class, seq))?;
            meta.insert(NEXT_SEQ, (seq + 1).to_be_bytes().as_slice())?;

            while total > self.limit {
                let oldest = |class: u8| -> Result<Option<(Key, Vec<u8>)>, redb::Error> {
                    Ok(outbox.range((class, 0)..=(class, u64::MAX))?.next().transpose()?.map(|(k, v)| (k.value(), v.value().to_vec())))
                };
                let Some((key, value)) = (match oldest(METRIC)? {
                    Some(found) => Some(found),
                    None => oldest(LOG)?,
                }) else {
                    break;
                };
                outbox.remove(key)?;
                total = total.saturating_sub(value.len() as u64);
                let dropped = decode(&value);
                if let Some(id) = dropped.as_ref().and_then(item_id) {
                    items.remove(id)?;
                }
                // Tell the reader of that job's log that its beginning is missing.
                if let Some(Payload::JobLog(dropped)) = dropped {
                    let mut next = None;
                    for entry in outbox.range((LOG, 0)..=(LOG, u64::MAX))? {
                        let (k, v) = entry?;
                        if let Some(Payload::JobLog(log)) = decode(v.value())
                            && log.job_id == dropped.job_id
                        {
                            next = Some((k.value(), v.value().len() as u64, log));
                            break;
                        }
                    }
                    if let Some((key, old_len, mut log)) = next
                        && !log.truncated
                    {
                        log.truncated = true;
                        let updated = encode(Payload::JobLog(log));
                        total = total + updated.len() as u64 - old_len;
                        outbox.insert(key, updated.as_slice())?;
                    }
                }
            }
            meta.insert(BYTES, total.to_be_bytes().as_slice())?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The most important unsent items that `wanted` accepts, skipping those already in flight.
    pub fn next_batch(
        &self,
        in_flight: &HashSet<Key>,
        max: usize,
        wanted: impl Fn(&Payload) -> bool,
    ) -> Result<Vec<(Key, Payload)>, redb::Error> {
        let tx = self.db.begin_read()?;
        let outbox = tx.open_table(OUTBOX)?;
        let mut batch = Vec::new();
        for entry in outbox.iter()? {
            if batch.len() >= max {
                break;
            }
            let (key, value) = entry?;
            if !in_flight.contains(&key.value())
                && let Some(payload) = decode(value.value())
                && wanted(&payload)
            {
                batch.push((key.value(), payload));
            }
        }
        Ok(batch)
    }

    /// Forgets acknowledged items and returns their keys.
    pub fn ack(&self, ids: &[String]) -> Result<Vec<Key>, redb::Error> {
        let tx = self.db.begin_write()?;
        let mut removed = Vec::new();
        {
            let mut outbox = tx.open_table(OUTBOX)?;
            let mut items = tx.open_table(ITEMS)?;
            let mut meta = tx.open_table(META)?;
            let mut total = read_u64(&meta, BYTES)?;
            for id in ids {
                let Some(key) = items.remove(id.as_str())?.map(|v| v.value()) else { continue };
                if let Some(value) = outbox.remove(key)? {
                    total = total.saturating_sub(value.value().len() as u64);
                }
                removed.push(key);
            }
            meta.insert(BYTES, total.to_be_bytes().as_slice())?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn outbox_bytes(&self) -> Result<u64, redb::Error> {
        let tx = self.db.begin_read()?;
        read_u64(&tx.open_table(META)?, BYTES)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, redb::Error> {
        let tx = self.db.begin_read()?;
        Ok(tx.open_table(META)?.get(key)?.map(|v| v.value().to_vec()))
    }

    fn put(&self, key: &str, value: &[u8]) -> Result<(), redb::Error> {
        let tx = self.db.begin_write()?;
        tx.open_table(META)?.insert(key, value)?;
        tx.commit()?;
        Ok(())
    }

    pub fn applied(&self) -> Result<Applied, redb::Error> {
        Ok(self.get(APPLIED)?.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default())
    }

    pub fn set_applied(&self, applied: &Applied) -> Result<(), redb::Error> {
        self.put(APPLIED, &serde_json::to_vec(applied).expect("applied state serialises"))
    }

    /// The last verified desired state, so it can be re-applied while the control plane is away.
    pub fn desired(&self) -> Result<Option<Vec<u8>>, redb::Error> {
        self.get(DESIRED)
    }

    pub fn set_desired(&self, signed: &[u8]) -> Result<(), redb::Error> {
        self.put(DESIRED, signed)
    }

    /// The outcome of a job that was already carried out, so a repeat is answered, not rerun.
    pub fn job_outcome(&self, job_id: &str) -> Result<Option<(bool, String)>, redb::Error> {
        Ok(self.get(&format!("job:{job_id}"))?.and_then(|b| serde_json::from_slice(&b).ok()))
    }

    pub fn set_job_outcome(&self, job_id: &str, success: bool, message: &str) -> Result<(), redb::Error> {
        self.put(&format!("job:{job_id}"), &serde_json::to_vec(&(success, message)).expect("outcome serialises"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(limit: u64) -> Store {
        Store::open(&crate::testing::tempdir().join("state.db"), limit).unwrap()
    }

    fn result(id: &str) -> Item {
        Item::Result(JobResult { item_id: id.into(), job_id: id.into(), success: true, ..Default::default() })
    }
    fn log(id: &str, job: &str, len: usize) -> Item {
        Item::Log(JobLog { item_id: id.into(), job_id: job.into(), data: vec![b'x'; len], truncated: false })
    }
    fn metric(id: &str) -> Item {
        Item::Metrics(Metrics { item_id: id.into(), at_unix_ms: 1, ..Default::default() })
    }

    fn ids(store: &Store) -> Vec<String> {
        store.next_batch(&HashSet::new(), 10_000, |_| true).unwrap().iter().map(|(_, p)| item_id(p).unwrap().to_owned()).collect()
    }

    #[test]
    fn results_are_delivered_first_and_acked_items_disappear() {
        let s = store(DEFAULT_OUTBOX_LIMIT);
        s.push(metric("m1")).unwrap();
        s.push(log("l1", "j", 10)).unwrap();
        s.push(result("r1")).unwrap();
        assert_eq!(ids(&s), ["r1", "l1", "m1"]);
        assert_eq!(s.ack(&["l1".into(), "unknown".into()]).unwrap().len(), 1);
        assert_eq!(ids(&s), ["r1", "m1"]);
        s.ack(&["r1".into(), "m1".into()]).unwrap();
        assert_eq!(s.outbox_bytes().unwrap(), 0);
    }

    #[test]
    fn a_full_outbox_drops_metrics_then_old_log_output_but_never_results() {
        let limit = 4 * 1024;
        let s = store(limit);
        for i in 0..400 {
            s.push(result(&format!("r{i:03}"))).unwrap();
            s.push(metric(&format!("m{i:03}"))).unwrap();
            s.push(log(&format!("l{i:03}"), "job", 200)).unwrap();
        }
        let kept = ids(&s);
        // Results alone exceed the limit; all of them are still there and nothing else is.
        assert_eq!(kept.iter().filter(|i| i.starts_with('r')).count(), 400);
        assert_eq!(kept.len(), 400);
        assert!(s.outbox_bytes().unwrap() > limit, "the limit gives way rather than lose a result");
    }

    #[test]
    fn the_log_tail_is_kept_and_marked() {
        let s = store(2_000);
        for i in 0..30 {
            s.push(metric(&format!("m{i}"))).unwrap();
            s.push(log(&format!("l{i}"), "job", 200)).unwrap();
        }
        assert!(s.outbox_bytes().unwrap() <= 2_000);
        let batch = s.next_batch(&HashSet::new(), 100, |_| true).unwrap();
        let logs: Vec<&JobLog> = batch.iter().filter_map(|(_, p)| if let Payload::JobLog(l) = p { Some(l) } else { None }).collect();
        assert!(!logs.is_empty() && logs.len() < 30);
        assert_eq!(logs.last().unwrap().item_id, "l29", "the newest output survives");
        assert!(logs[0].truncated, "the oldest surviving chunk says output is missing");
        assert!(!batch.iter().any(|(_, p)| matches!(p, Payload::Metrics(_))), "metrics go before logs");
    }

    #[test]
    fn one_huge_chunk_is_cut_to_its_tail() {
        let s = store(1_000);
        s.push(log("l", "job", 100_000)).unwrap();
        assert!(s.outbox_bytes().unwrap() <= 1_000);
        assert_eq!(ids(&s), ["l"]);

        let roomy = store(DEFAULT_OUTBOX_LIMIT);
        roomy.push(log("big", "job", 3 * bn_proto::MAX_AGENT_FRAME_BYTES)).unwrap();
        assert!(roomy.outbox_bytes().unwrap() < bn_proto::MAX_AGENT_FRAME_BYTES as u64, "it must fit in one frame");
    }

    #[test]
    fn state_survives_reopening() {
        let path = crate::testing::tempdir().join("state.db");
        let applied = Applied { epoch: "e".into(), revision: 7, holding: true, retired: vec!["d".into()] };
        {
            let s = Store::open(&path, DEFAULT_OUTBOX_LIMIT).unwrap();
            s.set_applied(&applied).unwrap();
            s.set_desired(b"signed").unwrap();
            s.set_job_outcome("j", false, "no").unwrap();
            s.push(result("r")).unwrap();
        }
        let s = Store::open(&path, DEFAULT_OUTBOX_LIMIT).unwrap();
        assert_eq!(s.applied().unwrap(), applied);
        assert_eq!(s.desired().unwrap().as_deref(), Some(&b"signed"[..]));
        assert_eq!(s.job_outcome("j").unwrap(), Some((false, "no".into())));
        assert_eq!(ids(&s), ["r"]);
    }
}
