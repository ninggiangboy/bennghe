// SPDX-License-Identifier: AGPL-3.0-only
//! Periodic node housekeeping: offline detection, agent rollouts and retention.
use std::time::{Duration, Instant};

use serde_json::json;

use crate::{
    app::AppState,
    cluster::rollout,
    events::{self, Event, kind},
    metrics,
};

const TICK: Duration = Duration::from_secs(10);
/// A node is offline after this long without a heartbeat (they arrive every 15 seconds).
pub const OFFLINE_AFTER_SECS: i32 = 60;
/// After the control plane starts, nodes get this long to reconnect before any is called offline.
const STARTUP_GRACE: Duration = Duration::from_secs(90);

pub async fn run(app: AppState) {
    let started = Instant::now();
    let mut tick = tokio::time::interval(TICK);
    let mut last_purge: Option<Instant> = None;
    loop {
        tick.tick().await;
        if started.elapsed() >= STARTUP_GRACE
            && let Err(e) = mark_offline(&app, OFFLINE_AFTER_SECS).await
        {
            tracing::warn!(error = %e, "offline detection failed");
        }
        if let Err(e) = rollout::tick(&app).await {
            tracing::warn!(error = %e, "agent rollout step failed");
        }
        if let Err(e) = crate::swarmctl::removal::tick(&app).await {
            tracing::warn!(error = %e, "node removal step failed");
        }
        if last_purge.is_none_or(|t| t.elapsed() >= Duration::from_secs(600)) {
            last_purge = Some(Instant::now());
            if let Err(e) = purge(&app).await {
                tracing::warn!(error = %e, "purging old node data failed");
            }
        }
    }
}

/// Marks silent nodes offline and emits `node.offline` once for each.
pub async fn mark_offline(app: &AppState, after_secs: i32) -> Result<u64, sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    let rows = sqlx::query!(
        "update nodes set status = 'offline'
          where status = 'online' and (last_seen_at is null or last_seen_at < now() - make_interval(secs => $1::int))
      returning id, cluster_id, name",
        after_secs
    )
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        events::emit(
            &mut tx,
            Event {
                kind: kind::NODE_OFFLINE,
                project_id: None,
                data: json!({ "cluster_id": row.cluster_id, "node_id": row.id, "name": row.name }),
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(rows.len() as u64)
}

async fn purge(app: &AppState) -> Result<(), sqlx::Error> {
    metrics::purge(&app.pool).await?;
    // Event ids are only needed while an agent might still redeliver them.
    sqlx::query!("delete from agent_events where received_at < now() - interval '30 days'").execute(&app.pool).await?;
    sqlx::query!("delete from join_tokens where expires_at < now() - interval '1 day'").execute(&app.pool).await?;
    Ok(())
}
