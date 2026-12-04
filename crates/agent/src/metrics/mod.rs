// SPDX-License-Identifier: AGPL-3.0-only
//! Host figures read straight from `/proc`, without a system-information library.
use std::{fs, path::Path};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSample {
    pub cpu_percent: f64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_total_bytes: u64,
    pub load1: f64,
    pub agent_rss_bytes: u64,
}

/// `(busy, total)` jiffies from the first line of `/proc/stat`.
fn parse_cpu(stat: &str) -> Option<(u64, u64)> {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal; guest time is already inside user.
    let values: Vec<u64> = fields.take(8).filter_map(|v| v.parse().ok()).collect();
    if values.len() < 5 {
        return None;
    }
    let total: u64 = values.iter().sum();
    Some((total - values[3] - values[4], total))
}

fn kib_field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.strip_prefix(name).is_some_and(|r| r.starts_with(':')))?;
    line.split_ascii_whitespace().nth(1)?.parse::<u64>().ok().map(|kib| kib * 1024)
}

/// `(used, total)` in bytes. "Used" is what could not be handed to a new program.
fn parse_memory(meminfo: &str) -> Option<(u64, u64)> {
    let total = kib_field(meminfo, "MemTotal")?;
    let available = kib_field(meminfo, "MemAvailable")?;
    Some((total.saturating_sub(available), total))
}

fn parse_load(loadavg: &str) -> Option<f64> {
    loadavg.split_ascii_whitespace().next()?.parse().ok()
}

fn parse_rss(status: &str) -> Option<u64> {
    kib_field(status, "VmRSS")
}

pub fn memory_total() -> u64 {
    fs::read_to_string("/proc/meminfo").ok().and_then(|t| parse_memory(&t)).map_or(0, |(_, total)| total)
}

/// `(used, total)` of the filesystem holding `path`, counted the way `df` does: blocks reserved
/// for root are neither used nor available.
pub fn disk(path: &Path) -> (u64, u64) {
    let Ok(stat) = rustix::fs::statvfs(path) else { return (0, 0) };
    let used = stat.f_blocks.saturating_sub(stat.f_bfree).saturating_mul(stat.f_frsize);
    let available = stat.f_bavail.saturating_mul(stat.f_frsize);
    (used, used.saturating_add(available))
}

#[derive(Default)]
pub struct Sampler {
    previous_cpu: Option<(u64, u64)>,
}

impl Sampler {
    /// Values that cannot be read stay zero.
    pub fn sample(&mut self, data_dir: &Path) -> HostSample {
        let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
        let mut sample = HostSample::default();
        if let Some((busy, total)) = parse_cpu(&read("/proc/stat")) {
            if let Some((previous_busy, previous_total)) = self.previous_cpu
                && total > previous_total
            {
                sample.cpu_percent = busy.saturating_sub(previous_busy) as f64 / (total - previous_total) as f64 * 100.0;
            }
            self.previous_cpu = Some((busy, total));
        }
        if let Some((used, total)) = parse_memory(&read("/proc/meminfo")) {
            (sample.memory_used_bytes, sample.memory_total_bytes) = (used, total);
        }
        (sample.disk_used_bytes, sample.disk_total_bytes) = disk(data_dir);
        sample.load1 = parse_load(&read("/proc/loadavg")).unwrap_or(0.0);
        sample.agent_rss_bytes = parse_rss(&read("/proc/self/status")).unwrap_or(0);
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        assert_eq!(parse_cpu("cpu  100 0 50 800 50 0 0 0 7 0\ncpu0 1 2 3 4 5"), Some((150, 1000)));
        assert_eq!(parse_cpu("intr 1"), None);
        let meminfo = "MemTotal:        512000 kB\nMemFree:          1000 kB\nMemAvailable:    312000 kB\n";
        assert_eq!(parse_memory(meminfo), Some((200_000 * 1024, 512_000 * 1024)));
        assert_eq!(parse_load("0.52 0.58 0.59 1/389 1234"), Some(0.52));
        assert_eq!(parse_rss("Name:\tx\nVmHWM:\t 999 kB\nVmRSS:\t  1204 kB\n"), Some(1204 * 1024));
    }

    #[test]
    fn disk_usage_of_a_real_directory_is_sane() {
        let (used, total) = disk(&crate::testing::tempdir());
        assert!(total > 0 && used <= total);
    }
}
