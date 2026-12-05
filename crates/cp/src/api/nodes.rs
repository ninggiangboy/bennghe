// SPDX-License-Identifier: AGPL-3.0-only
//! Nodes of a cluster: joining, status, metrics, revocation and address confirmation.
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use bn_proto::auth::fingerprint;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use super::clusters::refuse_while_pending;
use crate::{
    app::AppState,
    audit::{self, Entry},
    config::Config,
    enroll,
    error::{ApiError, ApiResult, ErrorBody},
    httpserver::Authn,
    metrics::{self, MetricPoint},
};

#[derive(Serialize, ToSchema)]
pub struct JoinToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    /// Command to run as root on the new server.
    pub command: String,
}

fn install_command(config: &Config, domain: &str, cp_fingerprint: &str, token: &str) -> String {
    let scheme = if config.insecure_cookies { "http" } else { "https" };
    let release = format!("{}/v{}", config.agent_release_base, config.agent_version);
    let mut command =
        format!("curl -fsSL {release}/install-agent.sh | sudo sh -s -- --cp {scheme}://{domain} --cp-key {cp_fingerprint} --token {token}");
    // The published script already knows where it came from; only a mirror has to be spelled out.
    if config.agent_release_base != crate::config::DEFAULT_RELEASE_BASE {
        command.push_str(&format!(" --release-url {release}"));
    }
    command
}

#[utoipa::path(
    operation_id = "nodes_join_token_create",
    post,
    path = "/api/v1/clusters/{cluster_id}/join-tokens",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 201, description = "Shown once", body = JoinToken), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.join_token.create", "scope": "cluster"}))),
)]
pub async fn join_token_create(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path(cluster_id): Path<Uuid>,
) -> ApiResult<(StatusCode, Json<JoinToken>)> {
    let domain = app
        .config
        .public_domain
        .clone()
        .ok_or_else(|| ApiError::conflict("set BN_PUBLIC_DOMAIN on the control plane so agents know where to connect"))?;
    let mut tx = app.pool.begin().await?;
    sqlx::query_scalar!("select id from clusters where id = $1 for share", cluster_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("no such cluster"))?;
    let token = enroll::create_token(&mut tx, cluster_id, me.user_id).await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.join_token.create", "cluster").scope_id(Some(cluster_id)).meta(json!({ "expires_at": token.expires_at })),
    )
    .await?;
    tx.commit().await?;
    let key = fingerprint(app.identity.signing_key.verifying_key().as_bytes());
    let command = install_command(&app.config, &domain, &key, &token.token);
    Ok((StatusCode::CREATED, Json(JoinToken { command, token: token.token, expires_at: token.expires_at })))
}

#[derive(Serialize, ToSchema)]
pub struct Node {
    pub id: Uuid,
    pub name: String,
    /// `online`, `offline`, `removing` or `revoked`.
    pub status: String,
    /// `manager` or `worker`.
    pub swarm_role: String,
    pub is_leader: bool,
    /// This node's address in the WireGuard overlay, such as `10.77.0.2/24`.
    pub wg_address: Option<String>,
    /// Set by the agent once WireGuard, the firewall and the registry files are in place.
    pub ready: bool,
    /// Why the node is not ready, one line per unmet condition.
    pub not_ready: Vec<String>,
    /// `active` or `drain`.
    pub availability: String,
    pub ingress: bool,
    pub build: bool,
    pub agent_version: String,
    /// The agent is too old to be managed and can only be updated.
    pub outdated: bool,
    pub os: String,
    pub arch: String,
    pub kernel: String,
    pub docker_version: String,
    pub cpus: i32,
    pub memory_bytes: i64,
    pub public_ip: Option<String>,
    /// A new source address waiting for confirmation.
    pub pending_public_ip: Option<String>,
    /// The agent performs no deletions until the restored state is confirmed.
    pub holding: bool,
    /// The node has applied a newer state than the database knows.
    pub ahead: bool,
    pub disk_high: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub enrolled_at: DateTime<Utc>,
    pub cpu_percent: Option<f64>,
    pub memory_used_bytes: Option<i64>,
    pub disk_used_bytes: Option<i64>,
    pub disk_total_bytes: Option<i64>,
    pub agent_rss_bytes: Option<i64>,
}

async fn load(app: &AppState, cluster_id: Uuid, node_id: Option<Uuid>) -> Result<Vec<Node>, sqlx::Error> {
    // Revoked nodes stay listed so that their history is not silently lost.
    sqlx::query_as!(
        Node,
        r#"select n.id, n.name, n.status, n.swarm_role,
                  (c.leader_node_id is not distinct from n.id) as "is_leader!",
                  n.wg_address, n.ready, n.not_ready, n.availability, n.ingress, n.build,
                  n.agent_version,
                  (n.protocol_major > 0 and n.protocol_major < $3 - 1) as "outdated!",
                  n.os, n.arch, n.kernel, n.docker_version, n.cpus, n.memory_bytes, n.public_ip, n.pending_public_ip,
                  n.holding, n.ahead, n.disk_high, n.last_seen_at, n.enrolled_at,
                  m.cpu_percent as "cpu_percent?", m.memory_used_bytes as "memory_used_bytes?",
                  m.disk_used_bytes as "disk_used_bytes?", m.disk_total_bytes as "disk_total_bytes?",
                  m.agent_rss_bytes as "agent_rss_bytes?"
             from nodes n
             join clusters c on c.id = n.cluster_id
             left join lateral (
                 select cpu_percent, memory_used_bytes, disk_used_bytes, disk_total_bytes, agent_rss_bytes
                   from node_metrics where node_id = n.id and at > now() - interval '5 minutes'
                  order by at desc limit 1) m on true
            where n.cluster_id = $1 and ($2::uuid is null or n.id = $2)
            order by n.name, n.enrolled_at"#,
        cluster_id,
        node_id,
        i32::try_from(app.gateway.protocol_major).unwrap_or(i32::MAX)
    )
    .fetch_all(&app.pool)
    .await
}

#[utoipa::path(
    operation_id = "nodes_list",
    get,
    path = "/api/v1/clusters/{cluster_id}/nodes",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 200, body = Vec<Node>)),
    extensions(("x-permission" = json!({"action": "node.list", "scope": "cluster"}))),
)]
pub async fn list(State(app): State<AppState>, Path(cluster_id): Path<Uuid>) -> ApiResult<Json<Vec<Node>>> {
    Ok(Json(load(&app, cluster_id, None).await?))
}

/// Loads a node only if it belongs to the cluster in the path, which is what was authorised.
async fn load_one(app: &AppState, cluster_id: Uuid, node_id: Uuid) -> ApiResult<Node> {
    load(app, cluster_id, Some(node_id)).await?.pop().ok_or_else(|| ApiError::not_found("no such node"))
}

#[utoipa::path(
    operation_id = "nodes_get",
    get,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    responses((status = 200, body = Node), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.read", "scope": "cluster"}))),
)]
pub async fn get(State(app): State<AppState>, Path((cluster_id, node_id)): Path<(Uuid, Uuid)>) -> ApiResult<Json<Node>> {
    Ok(Json(load_one(&app, cluster_id, node_id).await?))
}

#[utoipa::path(
    operation_id = "nodes_metrics",
    get,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/metrics",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    responses((status = 200, description = "Last 24 hours in five-minute steps", body = Vec<MetricPoint>), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.metrics.read", "scope": "cluster"}))),
)]
pub async fn node_metrics(
    State(app): State<AppState>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<Vec<MetricPoint>>> {
    load_one(&app, cluster_id, node_id).await?;
    Ok(Json(metrics::series(&app.pool, node_id).await?))
}

#[utoipa::path(
    operation_id = "nodes_revoke",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/revoke",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    responses((status = 204, description = "The node can no longer connect"), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.revoke", "scope": "cluster"}))),
)]
pub async fn revoke(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    refuse_while_pending(&mut tx, cluster_id, app.identity.epoch).await?;
    let name = sqlx::query_scalar!(
        "update nodes set status = 'revoked', revoked_at = now() where id = $1 and cluster_id = $2 and status <> 'revoked'
         returning name",
        node_id,
        cluster_id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::not_found("no such node"))?;
    sqlx::query!("update clusters set leader_node_id = null where id = $1 and leader_node_id = $2", cluster_id, node_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query!(
        "update node_jobs set status = 'failed', message = 'the node was revoked', finished_at = now()
          where node_id = $1 and status in ('queued', 'sent')",
        node_id
    )
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.revoke", "cluster").scope_id(Some(cluster_id)).resource("node", node_id).meta(json!({ "name": name })),
    )
    .await?;
    tx.commit().await?;
    app.gateway.sessions.disconnect(node_id);
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    operation_id = "nodes_confirm_ip",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/confirm-ip",
    tag = "nodes",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    responses((status = 204, description = "New address accepted"), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.ip.confirm", "scope": "cluster"}))),
)]
pub async fn confirm_ip(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    let address = sqlx::query_scalar!(
        r#"update nodes set public_ip = pending_public_ip, pending_public_ip = null
            where id = $1 and cluster_id = $2 and pending_public_ip is not null and status <> 'revoked'
        returning public_ip as "public_ip!""#,
        node_id,
        cluster_id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::not_found("no address change is waiting for this node"))?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.ip.confirm", "cluster")
            .scope_id(Some(cluster_id))
            .resource("node", node_id)
            .meta(json!({ "public_ip": address })),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
