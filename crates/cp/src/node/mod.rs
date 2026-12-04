// SPDX-License-Identifier: AGPL-3.0-only
//! Node records: what agents report and what the control plane concludes from it.
pub mod monitor;

use bn_proto::agent::{AppliedState, NodeInfo};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::events::{self, Event, kind};

/// Disk usage above this raises `node.disk_high`; it clears again below `DISK_CLEAR_PERCENT`.
pub const DISK_HIGH_PERCENT: f64 = 90.0;
pub const DISK_CLEAR_PERCENT: f64 = 85.0;

/// Records a successful handshake. A changed source address is parked for an admin to confirm:
/// peers and DNS records must never follow it on their own.
pub async fn connected(
    pool: &PgPool,
    node_id: Uuid,
    agent_version: &str,
    protocol_major: u32,
    info: &NodeInfo,
    ip: Option<&str>,
) -> Result<(), sqlx::Error> {
    let int = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    let mut tx = pool.begin().await?;
    let before = sqlx::query!("select cluster_id, public_ip, pending_public_ip from nodes where id = $1 for update", node_id)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query!(
        "update nodes set status = 'online', last_seen_at = now(), agent_version = $2, protocol_major = $3, hostname = $4,
                          os = $5, arch = $6, kernel = $7, docker_version = $8, docker_api_version = $9, cpus = $10,
                          memory_bytes = $11
          where id = $1 and status <> 'revoked'",
        node_id,
        agent_version,
        int(protocol_major),
        info.hostname,
        info.os,
        info.arch,
        info.kernel,
        info.docker_version,
        info.docker_api_version,
        int(info.cpus),
        i64::try_from(info.memory_bytes).unwrap_or(i64::MAX)
    )
    .execute(&mut *tx)
    .await?;
    if let Some(ip) = ip {
        match before.public_ip.as_deref() {
            None => {
                sqlx::query!("update nodes set public_ip = $2 where id = $1", node_id, ip).execute(&mut *tx).await?;
            }
            Some(known) if known == ip => {
                sqlx::query!("update nodes set pending_public_ip = null where id = $1", node_id).execute(&mut *tx).await?;
            }
            Some(known) if before.pending_public_ip.as_deref() != Some(ip) => {
                sqlx::query!("update nodes set pending_public_ip = $2 where id = $1", node_id, ip).execute(&mut *tx).await?;
                events::emit(
                    &mut tx,
                    Event {
                        kind: kind::NODE_IP_CHANGE_PENDING,
                        project_id: None,
                        data: json!({ "cluster_id": before.cluster_id, "node_id": node_id, "from": known, "to": ip }),
                    },
                )
                .await?;
            }
            Some(_) => {}
        }
    }
    tx.commit().await
}

/// Stores what the agent says it has applied. A node ahead of the database means the database
/// was rewound (restored from a backup without rotating the epoch).
pub async fn report_applied(pool: &PgPool, node_id: Uuid, epoch: Uuid, applied: &AppliedState) -> Result<(), sqlx::Error> {
    let reported_epoch = applied.cp_epoch.parse::<Uuid>().ok();
    let revision = i64::try_from(applied.revision).unwrap_or(i64::MAX);
    let ahead = sqlx::query_scalar!(
        r#"update nodes set reported_epoch = $2::uuid, reported_revision = $3::bigint, holding = $4, last_seen_at = now(),
                  status = case when status = 'revoked' then status else 'online' end,
                  ahead = ($2::uuid is not distinct from $5::uuid and $3::bigint > desired_revision)
            where id = $1 returning ahead"#,
        node_id,
        reported_epoch,
        revision,
        applied.holding,
        Some(epoch)
    )
    .fetch_one(pool)
    .await?;
    if ahead {
        tracing::warn!(%node_id, revision, "node is ahead of the database; if it was restored, run `controlplane admin new-epoch`");
    }
    Ok(())
}

/// Raises or clears the disk alarm. The event is emitted once per transition.
pub async fn report_disk(pool: &PgPool, node_id: Uuid, used: u64, total: u64) -> Result<(), sqlx::Error> {
    if total == 0 {
        return Ok(());
    }
    let percent = used as f64 / total as f64 * 100.0;
    let high = match percent {
        p if p >= DISK_HIGH_PERCENT => true,
        p if p < DISK_CLEAR_PERCENT => false,
        _ => return Ok(()),
    };
    let mut tx = pool.begin().await?;
    let changed =
        sqlx::query_scalar!("update nodes set disk_high = $2 where id = $1 and disk_high <> $2 returning cluster_id", node_id, high)
            .fetch_optional(&mut *tx)
            .await?;
    if let (Some(cluster_id), true) = (changed, high) {
        events::emit(
            &mut tx,
            Event {
                kind: kind::NODE_DISK_HIGH,
                project_id: None,
                data: json!({ "cluster_id": cluster_id, "node_id": node_id, "percent": percent.round() }),
            },
        )
        .await?;
    }
    tx.commit().await
}
