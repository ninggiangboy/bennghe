// SPDX-License-Identifier: AGPL-3.0-only
//! Join tokens and the registration of new nodes.
use bn_proto::agent::NodeInfo;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    audit::{self, Actor, Entry},
    events::{self, Event, kind},
    netalloc,
    util::{random_base62, sha256},
};

pub const TOKEN_TTL: Duration = Duration::hours(1);
const PREFIX: &str = "bnj_";

pub struct JoinToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// Creates a one-time token in the caller's transaction. Only its hash is stored.
pub async fn create_token(tx: &mut sqlx::PgConnection, cluster_id: Uuid, created_by: Uuid) -> Result<JoinToken, sqlx::Error> {
    let token = format!("{PREFIX}{}", random_base62(32));
    let expires_at = Utc::now() + TOKEN_TTL;
    sqlx::query!(
        "insert into join_tokens (cluster_id, token_hash, created_by, expires_at) values ($1, $2, $3, $4)",
        cluster_id,
        sha256(token.as_bytes()),
        created_by,
        expires_at
    )
    .execute(tx)
    .await?;
    Ok(JoinToken { token, expires_at })
}

#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    #[error("the join token is unknown, used or expired")]
    BadToken,
    #[error("this key is already registered to a node")]
    KeyInUse,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub struct Enrolled {
    pub node_id: Uuid,
    pub cluster_id: Uuid,
    pub cluster_name: String,
}

/// Consumes the token and registers the node. The token is spent in the same transaction, so two
/// machines racing with one token cannot both get in.
pub async fn enroll(
    pool: &PgPool,
    epoch: Uuid,
    token: &str,
    public_key: &[u8],
    node: &NodeInfo,
    ip: Option<&str>,
) -> Result<Enrolled, EnrollError> {
    let mut tx = pool.begin().await?;
    let found = sqlx::query!(
        "select j.id, j.cluster_id, c.name as cluster_name, c.wg_subnet, c.wg_mtu from join_tokens j
           join clusters c on c.id = j.cluster_id
          where j.token_hash = $1 and j.used_at is null and j.expires_at > now() for update of j",
        sha256(token.as_bytes())
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(EnrollError::BadToken)?;

    // The address and the name are allocated inside the same transaction as the node row, so a
    // node never exists without an address in the mesh.
    let subnet = match netalloc::parse_subnet(found.wg_subnet.as_deref()) {
        Some(subnet) => subnet,
        None => {
            let allocated = netalloc::allocate_subnet(&mut tx).await?;
            sqlx::query!("update clusters set wg_subnet = $2 where id = $1", found.cluster_id, allocated.to_string())
                .execute(&mut *tx)
                .await?;
            allocated
        }
    };
    let address = netalloc::allocate_address(&mut tx, found.cluster_id, subnet).await?;
    let address = netalloc::interface_address(address, subnet);
    let wg_public_key = (!node.wg_public_key.is_empty()).then_some(node.wg_public_key.clone());

    let name = node_name(&node.hostname);
    let node_id = sqlx::query_scalar!(
        "insert into nodes (cluster_id, name, public_key, adopted_epoch, hostname, public_ip, wg_address, wg_public_key)
         values ($1, $2, $3, $4, $5, $6, $7, $8) returning id",
        found.cluster_id,
        name,
        public_key,
        epoch,
        node.hostname,
        ip,
        address,
        wg_public_key
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => EnrollError::KeyInUse,
        _ => e.into(),
    })?;
    sqlx::query!("update join_tokens set used_at = now(), node_id = $2 where id = $1", found.id, node_id).execute(&mut *tx).await?;

    let actor = Actor { user_id: None, token_id: None, ip: ip.map(str::to_owned) };
    audit::record(
        &mut tx,
        &actor,
        &Entry::new("node.enroll", "cluster")
            .scope_id(Some(found.cluster_id))
            .resource("node", node_id)
            .meta(json!({ "name": name, "join_token_id": found.id, "wg_address": address })),
    )
    .await?;
    events::emit(
        &mut tx,
        Event { kind: kind::NODE_ENROLLED, project_id: None, data: json!({ "cluster_id": found.cluster_id, "node_id": node_id }) },
    )
    .await?;
    tx.commit().await?;
    let _ = found.wg_mtu;
    Ok(Enrolled { node_id, cluster_id: found.cluster_id, cluster_name: found.cluster_name })
}

/// The hostname comes from the node, so it is only trusted as a label after cleaning.
fn node_name(hostname: &str) -> String {
    let clean: String = hostname.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).take(63).collect();
    if clean.is_empty() { "node".into() } else { clean }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_are_cleaned() {
        assert_eq!(node_name("web-1.example"), "web-1.example");
        assert_eq!(node_name("<script>"), "script");
        assert_eq!(node_name("  "), "node");
        assert_eq!(node_name(&"a".repeat(200)).len(), 63);
    }
}
