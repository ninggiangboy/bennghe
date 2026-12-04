// SPDX-License-Identifier: AGPL-3.0-only
//! Node resource samples: raw rows for 24 hours, no rollups.
use bn_proto::agent::Metrics;
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

pub const RETENTION: Duration = Duration::hours(24);

/// Stores one sample. Samples outside the retention window (an agent catching up after a long
/// outage, or a node with a wrong clock) are dropped.
pub async fn insert(pool: &PgPool, node_id: Uuid, m: &Metrics) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    let Some(at) = DateTime::<Utc>::from_timestamp_millis(m.at_unix_ms) else { return Ok(()) };
    if at < now - RETENTION || at > now + Duration::minutes(5) {
        return Ok(());
    }
    let int = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    // NaN or infinity would later turn into `null` in the API.
    let real = |v: f64| if v.is_finite() { v } else { 0.0 };
    sqlx::query!(
        "insert into node_metrics (node_id, at, cpu_percent, memory_used_bytes, memory_total_bytes, disk_used_bytes,
             disk_total_bytes, load1, agent_rss_bytes, containers_running, containers_cpu_percent, containers_memory_bytes)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         on conflict (node_id, at) do nothing",
        node_id,
        at,
        real(m.cpu_percent),
        int(m.memory_used_bytes),
        int(m.memory_total_bytes),
        int(m.disk_used_bytes),
        int(m.disk_total_bytes),
        real(m.load1),
        int(m.agent_rss_bytes),
        i32::try_from(m.containers_running).unwrap_or(i32::MAX),
        real(m.containers_cpu_percent),
        int(m.containers_memory_bytes)
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Serialize, ToSchema)]
pub struct MetricPoint {
    pub at: DateTime<Utc>,
    pub cpu_percent: f64,
    pub memory_used_bytes: i64,
    pub memory_total_bytes: i64,
    pub disk_used_bytes: i64,
    pub disk_total_bytes: i64,
    pub load1: f64,
    pub agent_rss_bytes: i64,
    pub containers_running: i32,
}

/// The last 24 hours, averaged into five-minute buckets so a chart gets a few hundred points.
pub async fn series(pool: &PgPool, node_id: Uuid) -> Result<Vec<MetricPoint>, sqlx::Error> {
    sqlx::query_as!(
        MetricPoint,
        r#"select date_bin('5 minutes', at, timestamptz '2000-01-01') as "at!",
                  avg(cpu_percent) as "cpu_percent!",
                  avg(memory_used_bytes)::bigint as "memory_used_bytes!",
                  max(memory_total_bytes) as "memory_total_bytes!",
                  avg(disk_used_bytes)::bigint as "disk_used_bytes!",
                  max(disk_total_bytes) as "disk_total_bytes!",
                  avg(load1) as "load1!",
                  max(agent_rss_bytes) as "agent_rss_bytes!",
                  max(containers_running) as "containers_running!"
             from node_metrics
            where node_id = $1 and at > now() - interval '24 hours'
            group by 1 order by 1"#,
        node_id
    )
    .fetch_all(pool)
    .await
}

/// Deletes samples older than the retention window.
pub async fn purge(pool: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query!("delete from node_metrics where at < now() - interval '24 hours'").execute(pool).await?.rows_affected())
}
