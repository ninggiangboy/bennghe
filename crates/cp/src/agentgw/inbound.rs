// SPDX-License-Identifier: AGPL-3.0-only
//! Handling of messages from an authenticated agent.
use bn_proto::agent::{AgentEvent, Heartbeat, JobLog, JobResult, ObservedState, SwarmJoinTokens, envelope::Payload};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use super::authz::{self, Level, NodeRole};
use crate::{
    app::AppState,
    audit::{self, Actor, Entry},
    cluster::rollout,
    metrics, node,
};

const EVENT_DATA_LIMIT: usize = 64 * 1024;
/// Largest log kept per job; older chunks are dropped first.
const JOB_LOG_LIMIT: i64 = 5 * 1024 * 1024;

pub struct Peer {
    pub node_id: Uuid,
    pub cluster_id: Uuid,
    pub level: Level,
    pub ip: Option<String>,
    /// Refusals already audited in this session, so a broken agent cannot flood the log.
    pub denials: u32,
}

async fn role(app: &AppState, peer: &Peer) -> Result<NodeRole, sqlx::Error> {
    let row = sqlx::query!(
        r#"select n.swarm_role, (c.leader_node_id is not distinct from n.id) as "leader!"
             from nodes n join clusters c on c.id = n.cluster_id where n.id = $1"#,
        peer.node_id
    )
    .fetch_one(&app.pool)
    .await?;
    Ok(match (row.swarm_role.as_str(), row.leader) {
        ("manager", true) => NodeRole::Leader,
        ("manager", false) => NodeRole::Manager,
        _ => NodeRole::Worker,
    })
}

async fn deny(app: &AppState, peer: &mut Peer, what: &str, reason: &str) {
    tracing::warn!(node_id = %peer.node_id, what, reason, "refused a message from an agent");
    if peer.denials >= 10 {
        return;
    }
    peer.denials += 1;
    let actor = Actor { user_id: None, token_id: None, ip: peer.ip.clone() };
    let entry = Entry::new("agent.message", "cluster")
        .scope_id(Some(peer.cluster_id))
        .resource("node", peer.node_id)
        .meta(json!({ "message": what, "reason": reason }));
    audit::record_denied(&app.pool, &actor, &entry, reason).await;
}

/// Processes one message and returns the outbox item ids the agent may now forget.
pub async fn handle(app: &AppState, peer: &mut Peer, payload: Payload) -> Result<Vec<String>, sqlx::Error> {
    let kind = authz::kind(&payload);
    // The role only matters for one message type; skip the query for the rest.
    let node_role = if kind == authz::Kind::SwarmJoinTokens { role(app, peer).await? } else { NodeRole::Worker };
    if !authz::allowed(peer.level, node_role, kind) {
        // An outdated agent keeps sending what it always sent; that is not an attack.
        if peer.level == Level::Full {
            deny(app, peer, &format!("{kind:?}"), "not_allowed_for_this_node").await;
        }
        return Ok(Vec::new());
    }
    match payload {
        Payload::Heartbeat(beat) => {
            heartbeat(app, peer, beat).await?;
            Ok(Vec::new())
        }
        Payload::Metrics(sample) => {
            metrics::insert(&app.pool, peer.node_id, &sample).await?;
            // Only a fresh sample says anything about the disk now.
            if (Utc::now().timestamp_millis() - sample.at_unix_ms).abs() < 120_000 {
                node::report_disk(&app.pool, peer.node_id, sample.disk_used_bytes, sample.disk_total_bytes).await?;
            }
            Ok(vec![sample.item_id])
        }
        Payload::Event(event) => store_event(app, peer, event).await,
        Payload::JobResult(result) => job_result(app, peer, result).await,
        Payload::JobLog(log) => job_log(app, peer, log).await,
        Payload::ObservedState(observed) => {
            observed_state(app, peer, observed).await?;
            Ok(Vec::new())
        }
        // Authorised for the leader only; the tokens are sealed and kept for the next node that joins.
        Payload::SwarmJoinTokens(tokens) => {
            swarm_tokens(app, peer, tokens).await?;
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

/// Stores tokens read from the Swarm, encrypted with the master key and bound to the cluster row.
async fn swarm_tokens(app: &AppState, peer: &Peer, tokens: SwarmJoinTokens) -> Result<(), sqlx::Error> {
    if tokens.worker.is_empty() || tokens.manager.is_empty() {
        return Ok(());
    }
    let aad = format!("clusters:swarm_tokens:{}", peer.cluster_id);
    let seal = |value: &str| {
        app.secrets.seal(&aad, value.as_bytes()).map_err(|e| {
            tracing::error!(error = %e, "sealing the Swarm join tokens failed");
            sqlx::Error::Protocol("sealing the Swarm join tokens failed".into())
        })
    };
    let worker = seal(&tokens.worker)?;
    let manager = seal(&tokens.manager)?;
    let changed = sqlx::query!(
        "update clusters set swarm_id = coalesce(nullif($2::text, ''), swarm_id), swarm_manager_addr = nullif($3::text, ''),
                          swarm_token_key_id = $4, swarm_worker_token = $5, swarm_manager_token = $6
          where id = $1 and (swarm_worker_token is distinct from $5 or swarm_manager_token is distinct from $6)
        returning id",
        peer.cluster_id,
        tokens.swarm_id,
        tokens.manager_addr,
        worker.key_id,
        worker.data,
        manager.data
    )
    .fetch_optional(&app.pool)
    .await?;
    if changed.is_some() {
        tracing::info!(cluster_id = %peer.cluster_id, swarm_id = %tokens.swarm_id, "stored new Swarm join tokens");
    }
    Ok(())
}

async fn heartbeat(app: &AppState, peer: &Peer, beat: Heartbeat) -> Result<(), sqlx::Error> {
    if peer.level == Level::UpdateOnly {
        sqlx::query!("update nodes set last_seen_at = now(), status = 'online' where id = $1 and status <> 'revoked'", peer.node_id)
            .execute(&app.pool)
            .await?;
        return Ok(());
    }
    node::report_applied(&app.pool, peer.node_id, app.identity.epoch, &beat.applied.unwrap_or_default()).await?;
    if let Some(swarm) = &beat.swarm {
        // The Swarm state says whether a joining node got in, and whether a drain finished.
        sqlx::query!(
            "update nodes set swarm_active = $2, drained = $3 where id = $1 and status <> 'revoked'",
            peer.node_id,
            swarm.active,
            swarm.drained
        )
        .execute(&app.pool)
        .await?;
        if swarm.leader {
            // Only a node the control plane made a manager can claim leadership.
            sqlx::query!(
                "update clusters c set leader_node_id = n.id from nodes n
                  where n.id = $1 and n.cluster_id = c.id and n.swarm_role = 'manager' and c.leader_node_id is distinct from n.id",
                peer.node_id
            )
            .execute(&app.pool)
            .await?;
        }
    }
    Ok(())
}

async fn store_event(app: &AppState, peer: &Peer, event: AgentEvent) -> Result<Vec<String>, sqlx::Error> {
    let Ok(item) = event.item_id.parse::<Uuid>() else { return Ok(Vec::new()) };
    let at = DateTime::<Utc>::from_timestamp_millis(event.at_unix_ms).unwrap_or_else(Utc::now);
    // The node chooses these bytes, so their size is bounded before they are stored.
    let data: Value = if event.data_json.len() > EVENT_DATA_LIMIT {
        json!({ "truncated": true })
    } else {
        serde_json::from_str(&event.data_json).unwrap_or_else(|_| json!({}))
    };
    let kind: String = event.kind.chars().take(100).collect();
    // The leader reports the Swarm join tokens as an event; they are sealed and kept, never
    // stored as they arrived.
    if kind == JOIN_TOKENS_EVENT && peer.level == Level::Full {
        store_swarm_tokens(app, peer, &data).await?;
    }
    sqlx::query!(
        "insert into agent_events (item_id, node_id, kind, occurred_at, data) values ($1, $2, $3, $4, $5)
         on conflict (item_id) do nothing",
        item,
        peer.node_id,
        kind,
        at,
        data
    )
    .execute(&app.pool)
    .await?;
    Ok(vec![event.item_id])
}

/// Stored join tokens, encrypted with the master key and bound to the cluster row.
pub const JOIN_TOKENS_EVENT: &str = "swarm.join_tokens";

/// Stores tokens read from the Swarm. Only the node the control plane made leader may report
/// them, which the agent's authorisation already enforces for `SwarmJoinTokens`; an event is
/// the same information, so the same check applies here.
async fn store_swarm_tokens(app: &AppState, peer: &Peer, data: &Value) -> Result<(), sqlx::Error> {
    let token = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let worker = token("worker");
    let manager = token("manager");
    if worker.is_empty() || manager.is_empty() {
        return Ok(());
    }
    let leader = sqlx::query_scalar!(
        r#"select exists(select 1 from clusters where id = $1 and leader_node_id = $2) as "e!""#,
        peer.cluster_id,
        peer.node_id
    )
    .fetch_one(&app.pool)
    .await?;
    if !leader {
        deny(app, &mut Peer { denials: 0, ..clone_peer(peer) }, "swarm.join_tokens", "not_the_leader").await;
        return Ok(());
    }
    let aad = format!("clusters:swarm_tokens:{}", peer.cluster_id);
    let seal = |value: &str| {
        app.secrets.seal(&aad, value.as_bytes()).map_err(|e| {
            tracing::error!(error = %e, "sealing the Swarm join tokens failed");
            sqlx::Error::Protocol("sealing the Swarm join tokens failed".into())
        })
    };
    let worker = seal(&worker)?;
    let manager = seal(&manager)?;
    sqlx::query!(
        "update clusters set swarm_id = coalesce(nullif($2::text, ''), swarm_id), swarm_manager_addr = nullif($3::text, ''),
                          swarm_token_key_id = $4, swarm_worker_token = $5, swarm_manager_token = $6
          where id = $1",
        peer.cluster_id,
        token("swarm_id"),
        token("manager_addr"),
        worker.key_id,
        worker.data,
        manager.data
    )
    .execute(&app.pool)
    .await?;
    tracing::info!(cluster_id = %peer.cluster_id, "stored the Swarm join tokens");
    Ok(())
}

fn clone_peer(peer: &Peer) -> Peer {
    Peer { node_id: peer.node_id, cluster_id: peer.cluster_id, level: peer.level, ip: peer.ip.clone(), denials: peer.denials }
}

struct Job {
    kind: String,
    cluster_id: Uuid,
    node_id: Uuid,
}

/// Looks a job up and checks the node may report on it. `Ok(None)` means the report must be
/// refused or ignored; the second value says whether the agent may forget the item.
async fn reportable_job(app: &AppState, peer: &mut Peer, job_id: &str) -> Result<(Option<(Uuid, Job)>, bool), sqlx::Error> {
    let Ok(job_id) = job_id.parse::<Uuid>() else { return Ok((None, true)) };
    let job =
        sqlx::query_as!(Job, "select kind, cluster_id, node_id from node_jobs where id = $1", job_id).fetch_optional(&app.pool).await?;
    // A job this database does not know cannot be recorded (a restore may have lost it).
    let Some(job) = job else { return Ok((None, true)) };
    if !authz::may_report_job(peer.node_id, peer.cluster_id, job.cluster_id, job.node_id, &job.kind) {
        deny(app, peer, "JobResult", "job_of_another_node_or_cluster").await;
        return Ok((None, false));
    }
    Ok((Some((job_id, job)), true))
}

async fn job_result(app: &AppState, peer: &mut Peer, result: JobResult) -> Result<Vec<String>, sqlx::Error> {
    let (job, forget) = reportable_job(app, peer, &result.job_id).await?;
    if let Some((job_id, job)) = job {
        let status = if result.success { "succeeded" } else { "failed" };
        let message: String = result.message.chars().take(2000).collect();
        let changed = sqlx::query!(
            "update node_jobs set status = $2, exit_code = $3, message = $4, finished_at = now()
              where id = $1 and status in ('queued', 'sent')",
            job_id,
            status,
            result.exit_code,
            message
        )
        .execute(&app.pool)
        .await?;
        if changed.rows_affected() > 0 && !result.success && job.kind == rollout::JOB_KIND {
            rollout::fail(app, job.cluster_id, &message).await?;
        }
    }
    Ok(if forget { vec![result.item_id] } else { Vec::new() })
}

async fn job_log(app: &AppState, peer: &mut Peer, log: JobLog) -> Result<Vec<String>, sqlx::Error> {
    let Ok(item) = log.item_id.parse::<Uuid>() else { return Ok(Vec::new()) };
    let (job, forget) = reportable_job(app, peer, &log.job_id).await?;
    if let Some((job_id, _)) = job {
        sqlx::query!(
            "insert into node_job_logs (item_id, job_id, data, truncated) values ($1, $2, $3, $4) on conflict (item_id) do nothing",
            item,
            job_id,
            log.data,
            log.truncated
        )
        .execute(&app.pool)
        .await?;
        sqlx::query!(
            "delete from node_job_logs where item_id in (
                 select item_id from (
                     select item_id, sum(octet_length(data)) over (order by received_at desc, item_id) as total
                       from node_job_logs where job_id = $1) newest
                  where total > $2)",
            job_id,
            JOB_LOG_LIMIT
        )
        .execute(&app.pool)
        .await?;
    }
    Ok(if forget { vec![log.item_id] } else { Vec::new() })
}

async fn observed_state(app: &AppState, peer: &Peer, observed: ObservedState) -> Result<(), sqlx::Error> {
    if !observed.errors.is_empty() {
        tracing::warn!(node_id = %peer.node_id, errors = ?observed.errors, "agent could not apply part of its desired state");
    }
    tracing::info!(
        node_id = %peer.node_id,
        files = observed.files.len(),
        networks = observed.networks.len(),
        secrets = observed.secrets.len(),
        configs = observed.configs.len(),
        services = observed.services.len(),
        ready = observed.ready,
        "observed state"
    );
    // The readiness gate decides whether services may be scheduled here, so it is stored even
    // when it says no.
    let not_ready: Vec<String> = observed.not_ready.iter().take(10).cloned().collect();
    sqlx::query!(
        "update nodes set ready = $2, not_ready = $3 where id = $1 and status <> 'revoked'",
        peer.node_id,
        observed.ready,
        &not_ready
    )
    .execute(&app.pool)
    .await?;
    if let Some(swarm) = &observed.swarm {
        sqlx::query!(
            "update nodes set swarm_active = $2, drained = $3 where id = $1 and status <> 'revoked'",
            peer.node_id,
            swarm.active,
            swarm.drained
        )
        .execute(&app.pool)
        .await?;
    }
    // The leader reports the Swarm's nodes so the UI can show drain progress. Stored as a
    // snapshot, replaced on every report.
    if !observed.swarm_nodes.is_empty() {
        replace_swarm_nodes(app, peer, &observed.swarm_nodes).await?;
    }
    if let Some(applied) = observed.applied {
        node::report_applied(&app.pool, peer.node_id, app.identity.epoch, &applied).await?;
    }
    Ok(())
}

/// Replaces the stored Swarm node list of a cluster with what the leader just reported.
async fn replace_swarm_nodes(app: &AppState, peer: &Peer, nodes: &[bn_proto::agent::SwarmNodeReport]) -> Result<(), sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    sqlx::query!("delete from swarm_nodes where cluster_id = $1", peer.cluster_id).execute(&mut *tx).await?;
    for node in nodes {
        sqlx::query!(
            "insert into swarm_nodes (cluster_id, swarm_node_id, hostname, address, role, availability, state, tasks_running, leader)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) on conflict do nothing",
            peer.cluster_id,
            node.node_id,
            node.hostname,
            node.address,
            node.role,
            node.availability,
            node.state,
            i32::try_from(node.tasks_running).unwrap_or(i32::MAX),
            node.leader
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}
