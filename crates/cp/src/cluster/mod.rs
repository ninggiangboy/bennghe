// SPDX-License-Identifier: AGPL-3.0-only
//! Clusters: groups of nodes that will form one Swarm (phase 3).
pub mod rollout;

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::audit::{self, Actor, Entry};

/// Whether any live node of the cluster has not been confirmed for the current epoch. While this
/// is true nothing may be removed, because the database may be older than reality.
pub async fn pending_adoption(conn: &mut sqlx::PgConnection, cluster_id: Uuid, epoch: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"select exists(select 1 from nodes where cluster_id = $1 and status <> 'revoked' and adopted_epoch <> $2) as "e!""#,
        cluster_id,
        epoch
    )
    .fetch_one(conn)
    .await
}

/// Marks the database as restored. The control plane reads the epoch at start-up, so it has to
/// be restarted afterwards.
pub async fn rotate_epoch(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    let epoch = Uuid::new_v4();
    let mut tx = pool.begin().await?;
    sqlx::query!(
        "insert into settings (key, value) values ('cp_epoch', $1)
         on conflict (key) do update set value = excluded.value, updated_at = now()",
        serde_json::Value::String(epoch.to_string())
    )
    .execute(&mut *tx)
    .await?;
    let actor = Actor { user_id: None, token_id: None, ip: Some("host-cli".into()) };
    audit::record(&mut tx, &actor, &Entry::new("cluster.epoch.rotate", "global").meta(json!({ "epoch": epoch, "via": "host_cli" })))
        .await?;
    tx.commit().await?;
    Ok(epoch)
}
