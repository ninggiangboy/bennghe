// SPDX-License-Identifier: AGPL-3.0-only
//! Clusters: creation, removal, restore confirmation and agent rollouts.
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use super::extract::ApiJson;
use crate::{
    app::AppState,
    audit::{self, Entry},
    cluster::{self, rollout},
    desired,
    error::{ApiError, ApiResult, ErrorBody},
    httpserver::Authn,
    netalloc,
    rbac::Scope,
};

#[derive(Serialize, ToSchema)]
pub struct Cluster {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub node_count: i64,
    pub online_count: i64,
    /// An admin has to confirm the restored state before anything may be removed.
    pub pending_adoption: bool,
    pub agent_target_version: Option<String>,
    /// `idle`, `running` or `failed`.
    pub agent_rollout_state: String,
    pub agent_rollout_error: Option<String>,
}

async fn load(app: &AppState, ids: Option<&[Uuid]>) -> Result<Vec<Cluster>, sqlx::Error> {
    sqlx::query_as!(
        Cluster,
        r#"select c.id, c.name, c.created_at,
                  count(n.id) filter (where n.status <> 'revoked') as "node_count!",
                  count(n.id) filter (where n.status = 'online') as "online_count!",
                  coalesce(bool_or(n.status <> 'revoked' and n.adopted_epoch <> $2), false) as "pending_adoption!",
                  c.agent_target_version, c.agent_rollout_state, c.agent_rollout_error
             from clusters c left join nodes n on n.cluster_id = c.id
            where $1::uuid[] is null or c.id = any($1)
            group by c.id order by c.name"#,
        ids,
        app.identity.epoch
    )
    .fetch_all(&app.pool)
    .await
}

async fn load_one(app: &AppState, cluster_id: Uuid) -> ApiResult<Cluster> {
    load(app, Some(&[cluster_id])).await?.pop().ok_or_else(|| ApiError::not_found("no such cluster"))
}

#[utoipa::path(
    operation_id = "clusters_list",
    get,
    path = "/api/v1/clusters",
    tag = "clusters",
    responses((status = 200, description = "Clusters the caller can see", body = Vec<Cluster>)),
    extensions(("x-permission" = json!({"action": "cluster.list", "scope": "self"}))),
)]
pub async fn list(State(app): State<AppState>, Extension(me): Extension<Authn>) -> ApiResult<Json<Vec<Cluster>>> {
    let own: Vec<Uuid> = me.grants.scoped.keys().filter(|(s, _)| *s == Scope::Cluster).map(|(_, id)| *id).collect();
    let ids = me.grants.global.is_none().then_some(own.as_slice());
    Ok(Json(load(&app, ids).await?))
}

#[derive(Deserialize, ToSchema)]
pub struct CreateCluster {
    pub name: String,
}

#[utoipa::path(
    operation_id = "clusters_create",
    post,
    path = "/api/v1/clusters",
    tag = "clusters",
    request_body = CreateCluster,
    responses((status = 201, body = Cluster), (status = 400, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.create", "scope": "global"}))),
)]
pub async fn create(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    ApiJson(req): ApiJson<CreateCluster>,
) -> ApiResult<(StatusCode, Json<Cluster>)> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::bad_request("name must be 1 to 100 characters"));
    }
    let mut tx = app.pool.begin().await?;
    let subnet = netalloc::allocate_subnet(&mut tx).await?;
    let id = sqlx::query_scalar!(
        "insert into clusters (name, created_by, wg_subnet) values ($1, $2, $3) returning id",
        name,
        me.user_id,
        subnet.to_string()
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => ApiError::conflict("a cluster with that name already exists"),
        _ => e.into(),
    })?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("cluster.create", "global").resource("cluster", id).meta(json!({ "name": name, "wg_subnet": subnet.to_string() })),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(load_one(&app, id).await?)))
}

#[utoipa::path(
    operation_id = "clusters_get",
    get,
    path = "/api/v1/clusters/{cluster_id}",
    tag = "clusters",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 200, body = Cluster), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.read", "scope": "cluster"}))),
)]
pub async fn get(State(app): State<AppState>, Path(cluster_id): Path<Uuid>) -> ApiResult<Json<Cluster>> {
    Ok(Json(load_one(&app, cluster_id).await?))
}

/// Removal is blocked while a restore awaits confirmation: the database may be missing nodes.
pub(super) async fn refuse_while_pending(tx: &mut sqlx::PgConnection, cluster_id: Uuid, epoch: Uuid) -> ApiResult<()> {
    if cluster::pending_adoption(tx, cluster_id, epoch).await? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "ADOPTION_PENDING",
            "confirm the restored state of this cluster before removing anything",
        ));
    }
    Ok(())
}

#[utoipa::path(
    operation_id = "clusters_delete",
    delete,
    path = "/api/v1/clusters/{cluster_id}",
    tag = "clusters",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 204, description = "Deleted"), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.delete", "scope": "cluster", "reauth": true}))),
)]
pub async fn delete(State(app): State<AppState>, Extension(me): Extension<Authn>, Path(cluster_id): Path<Uuid>) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    let name = sqlx::query_scalar!("select name from clusters where id = $1 for update", cluster_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("no such cluster"))?;
    refuse_while_pending(&mut tx, cluster_id, app.identity.epoch).await?;
    let nodes: Vec<Uuid> = sqlx::query_scalar!("select id from nodes where cluster_id = $1", cluster_id).fetch_all(&mut *tx).await?;
    sqlx::query!("delete from memberships where scope = 'cluster' and scope_id = $1", cluster_id).execute(&mut *tx).await?;
    sqlx::query!("delete from clusters where id = $1", cluster_id).execute(&mut *tx).await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("cluster.delete", "cluster")
            .scope_id(Some(cluster_id))
            .resource("cluster", cluster_id)
            .meta(json!({ "name": name, "nodes": nodes.len() })),
    )
    .await?;
    tx.commit().await?;
    for node in nodes {
        app.gateway.sessions.disconnect(node);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    operation_id = "clusters_confirm_epoch",
    post,
    path = "/api/v1/clusters/{cluster_id}/confirm-epoch",
    tag = "clusters",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 204, description = "Agents may remove things again"), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.epoch.confirm", "scope": "cluster"}))),
)]
pub async fn confirm_epoch(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path(cluster_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    load_one(&app, cluster_id).await?;
    let mut tx = app.pool.begin().await?;
    let nodes: Vec<Uuid> = sqlx::query_scalar!(
        "update nodes set adopted_epoch = $2, ahead = false where cluster_id = $1 and status <> 'revoked' returning id",
        cluster_id,
        app.identity.epoch
    )
    .fetch_all(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("cluster.epoch.confirm", "cluster")
            .scope_id(Some(cluster_id))
            .meta(json!({ "epoch": app.identity.epoch, "nodes": nodes.len() })),
    )
    .await?;
    tx.commit().await?;
    for node in nodes {
        desired::push(&app, node).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct AgentUpdate {
    /// Release to install. Defaults to the one matching this control plane.
    pub version: Option<String>,
}

#[utoipa::path(
    operation_id = "clusters_agent_update",
    post,
    path = "/api/v1/clusters/{cluster_id}/agent-update",
    tag = "clusters",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    request_body = AgentUpdate,
    responses((status = 202, description = "Rollout started"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.agent_update", "scope": "cluster"}))),
)]
pub async fn agent_update(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path(cluster_id): Path<Uuid>,
    ApiJson(req): ApiJson<AgentUpdate>,
) -> ApiResult<StatusCode> {
    let version = req.version.unwrap_or_else(|| app.config.agent_version.clone());
    semver::Version::parse(&version).map_err(|_| ApiError::bad_request("version must look like 1.2.3"))?;
    load_one(&app, cluster_id).await?;
    let mut tx = app.pool.begin().await?;
    let started = sqlx::query!(
        "update clusters set agent_target_version = $2, agent_rollout_state = 'running', agent_rollout_error = null
          where id = $1 and agent_rollout_state <> 'running'",
        cluster_id,
        version
    )
    .execute(&mut *tx)
    .await?;
    if started.rows_affected() == 0 {
        return Err(ApiError::conflict("an update is already running for this cluster"));
    }
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("cluster.agent_update", "cluster").scope_id(Some(cluster_id)).meta(json!({ "version": version })),
    )
    .await?;
    tx.commit().await?;
    // The monitor advances rollouts too; this just avoids waiting for its next tick.
    if let Err(e) = rollout::tick(&app).await {
        tracing::warn!(error = %e, "starting the agent rollout failed; it will be retried");
    }
    Ok(StatusCode::ACCEPTED)
}
