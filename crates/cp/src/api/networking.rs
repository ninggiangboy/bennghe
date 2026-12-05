// SPDX-License-Identifier: AGPL-3.0-only
//! Cluster membership operations: roles, labels, drain, safe removal and the overlay settings.
//!
//! Every decision is made here and carried out by the agent; the control plane never talks to a
//! Docker socket. A removal is a small state machine in `node_removals` so a node that is offline
//! for a while still gets removed when it returns.
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{clusters::refuse_while_pending, extract::ApiJson};
use crate::{
    app::AppState,
    audit::{self, Entry},
    desired,
    error::{ApiError, ApiResult, ErrorBody},
    httpserver::Authn,
    swarmctl::{self, Role},
};

#[derive(Serialize, ToSchema)]
pub struct SwarmNodeView {
    pub swarm_node_id: String,
    pub hostname: String,
    pub address: String,
    pub role: String,
    pub availability: String,
    pub state: String,
    pub tasks_running: i32,
    pub leader: bool,
}

#[utoipa::path(
    operation_id = "clusters_swarm_nodes",
    get,
    path = "/api/v1/clusters/{cluster_id}/swarm-nodes",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    responses((status = 200, body = Vec<SwarmNodeView>), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.swarm.read", "scope": "cluster"}))),
)]
pub async fn swarm_nodes(State(app): State<AppState>, Path(cluster_id): Path<Uuid>) -> ApiResult<Json<Vec<SwarmNodeView>>> {
    let rows = sqlx::query!(
        "select swarm_node_id, hostname, address, role, availability, state, tasks_running, leader
           from swarm_nodes where cluster_id = $1 order by role, hostname",
        cluster_id
    )
    .fetch_all(&app.pool)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| SwarmNodeView {
                swarm_node_id: r.swarm_node_id,
                hostname: r.hostname,
                address: r.address,
                role: r.role,
                availability: r.availability,
                state: r.state,
                tasks_running: r.tasks_running,
                leader: r.leader,
            })
            .collect(),
    ))
}

#[derive(Deserialize, ToSchema)]
pub struct SetRole {
    /// `manager` or `worker`.
    pub role: String,
}

/// Promotes or demotes a node. Demoting the last of too few managers is refused.
#[utoipa::path(
    operation_id = "nodes_set_role",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/role",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    request_body = SetRole,
    responses((status = 204, description = "Changed"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.role.set", "scope": "cluster"}))),
)]
pub async fn set_role(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<SetRole>,
) -> ApiResult<StatusCode> {
    let role = match req.role.as_str() {
        "manager" => Role::Manager,
        "worker" => Role::Worker,
        other => return Err(ApiError::bad_request(format!("role must be `manager` or `worker`, not `{other}`"))),
    };
    let mut tx = app.pool.begin().await?;
    let current = sqlx::query!("select swarm_role, status from nodes where id = $1 and cluster_id = $2 for update", node_id, cluster_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("no such node"))?;
    if current.status == "revoked" || current.status == "removing" {
        return Err(ApiError::conflict("the node is being removed"));
    }
    if role == Role::Worker && current.swarm_role == "manager" {
        let managers: i64 = sqlx::query_scalar!(
            r#"select count(*) as "count!" from nodes
                where cluster_id = $1 and swarm_role = 'manager' and status <> 'revoked' and removed_at is null"#,
            cluster_id
        )
        .fetch_one(&mut *tx)
        .await?;
        if managers <= swarmctl::MANAGER_FLOOR {
            return Err(ApiError::conflict("demoting this node would leave fewer than three managers"));
        }
    }
    sqlx::query!("update nodes set swarm_role = $2 where id = $1", node_id, role.as_str()).execute(&mut *tx).await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.role.set", "cluster")
            .scope_id(Some(cluster_id))
            .resource("node", node_id)
            .meta(json!({ "role": role.as_str(), "from": current.swarm_role })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct SetLabels {
    pub ingress: Option<bool>,
    pub build: Option<bool>,
}

/// Marks a node as an ingress or build node. The readiness label itself belongs to the agent.
#[utoipa::path(
    operation_id = "nodes_set_labels",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/labels",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    request_body = SetLabels,
    responses((status = 204, description = "Changed"), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.label.set", "scope": "cluster"}))),
)]
pub async fn set_labels(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<SetLabels>,
) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    let changed = sqlx::query!(
        "update nodes set ingress = coalesce($3, ingress), build = coalesce($4, build)
          where id = $1 and cluster_id = $2 and status not in ('revoked', 'removing')",
        node_id,
        cluster_id,
        req.ingress,
        req.build
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found("no such node"));
    }
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.label.set", "cluster")
            .scope_id(Some(cluster_id))
            .resource("node", node_id)
            .meta(json!({ "ingress": req.ingress, "build": req.build })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, ToSchema)]
pub struct Drain {
    #[serde(default)]
    pub drain: bool,
}

/// Takes a node out of scheduling or puts it back. Drain is wanted, not immediate: the agent
/// applies it and the next heartbeat confirms.
#[utoipa::path(
    operation_id = "nodes_drain",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/drain",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    request_body = Drain,
    responses((status = 202, description = "Recorded; the agent applies it"), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.drain", "scope": "cluster"}))),
)]
pub async fn drain(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<Drain>,
) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    let changed = sqlx::query!(
        "update nodes set availability = $3 where id = $1 and cluster_id = $2 and status not in ('revoked', 'removing')",
        node_id,
        cluster_id,
        if req.drain { "drain" } else { "active" }
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found("no such node"));
    }
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.drain", "cluster").scope_id(Some(cluster_id)).resource("node", node_id).meta(json!({ "drain": req.drain })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, ToSchema)]
pub struct RemoveNode {
    /// Typed by the admin to confirm that data on the node may be lost.
    pub confirmation: String,
}

/// What blocks a removal, so the UI can offer to back up or move data first.
#[derive(Serialize, ToSchema)]
pub struct RemovalPreflight {
    pub blocked: bool,
    pub reasons: Vec<String>,
}

async fn preflight(app: &AppState, cluster_id: Uuid, node_id: Uuid) -> ApiResult<RemovalPreflight> {
    let node = sqlx::query!(
        "select name, swarm_role, status, build, ingress, wg_public_key from nodes where id = $1 and cluster_id = $2",
        node_id,
        cluster_id
    )
    .fetch_optional(&app.pool)
    .await?
    .ok_or_else(|| ApiError::not_found("no such node"))?;
    let mut reasons = Vec::new();
    // A Swarm node id is only known after it joins; match on the address the agent reports.
    let tasks: Vec<String> = sqlx::query_scalar!(
        "select coalesce(hostname, swarm_node_id) as \"name!\" from swarm_nodes
          where cluster_id = $1 and (hostname = $2 or address like $3) and tasks_running > 0",
        cluster_id,
        node.name,
        format!("%{}%", node.wg_public_key.as_deref().unwrap_or("<none>"))
    )
    .fetch_all(&app.pool)
    .await?;
    if !tasks.is_empty() {
        reasons.push(format!("{} Swarm node(s) still run tasks ({})", tasks.len(), tasks.join(", ")));
    }
    if node.build {
        reasons.push("the node is the cluster's build node".to_owned());
    }
    if node.ingress {
        reasons.push("the node is an ingress node".to_owned());
    }
    // A manager must be demoted first, and the cluster must keep three managers.
    if node.swarm_role == "manager" {
        let managers: i64 = sqlx::query_scalar!(
            r#"select count(*) as "count!" from nodes
                where cluster_id = $1 and swarm_role = 'manager' and status <> 'revoked' and removed_at is null"#,
            cluster_id
        )
        .fetch_one(&app.pool)
        .await?;
        if managers <= swarmctl::MANAGER_FLOOR {
            reasons.push("removing this manager would leave fewer than three managers".to_owned());
        } else {
            reasons.push("the node is a manager and will be demoted first".to_owned());
        }
    }
    Ok(RemovalPreflight { blocked: !tasks.is_empty() || node.build || node.ingress, reasons })
}

#[utoipa::path(
    operation_id = "nodes_removal_preflight",
    get,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/removal-preflight",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    responses((status = 200, body = RemovalPreflight), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.remove.preflight", "scope": "cluster"}))),
)]
pub async fn removal_preflight(
    State(app): State<AppState>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<RemovalPreflight>> {
    Ok(Json(preflight(&app, cluster_id, node_id).await?))
}

/// Starts a safe removal: drain, demote, leave, forget. Refused while data would be lost without
/// a second confirmation.
#[utoipa::path(
    operation_id = "nodes_remove",
    delete,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    request_body = RemoveNode,
    responses((status = 202, description = "Removal started"), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.remove", "scope": "cluster", "reauth": true}))),
)]
pub async fn remove(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<RemoveNode>,
) -> ApiResult<StatusCode> {
    let mut tx = app.pool.begin().await?;
    refuse_while_pending(&mut tx, cluster_id, app.identity.epoch).await?;
    tx.commit().await?;

    let check = preflight(&app, cluster_id, node_id).await?;
    let node = sqlx::query!("select name from nodes where id = $1 and cluster_id = $2", node_id, cluster_id)
        .fetch_optional(&app.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("no such node"))?;
    if check.blocked && req.confirmation.trim() != node.name {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "CONFIRMATION_REQUIRED",
            format!("type the node name to confirm that data on it may be lost: {}", check.reasons.join("; ")),
        ));
    }

    let mut tx = app.pool.begin().await?;
    let step = sqlx::query_scalar!(
        r#"update nodes set status = 'removing' where id = $1 and cluster_id = $2 and status <> 'revoked'
           returning case when swarm_role = 'manager' then 'demote' else 'leave' end as "step!""#,
        node_id,
        cluster_id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::conflict("the node is already being removed"))?;
    sqlx::query!(
        "insert into node_removals (node_id, cluster_id, step, drain_deadline, started_by)
         values ($1, $2, 'drain', now() + interval '10 minutes', $3)
         on conflict (node_id) do update set step = excluded.step, started_at = now(), error = null",
        node_id,
        cluster_id,
        me.user_id
    )
    .execute(&mut *tx)
    .await?;
    // The first step after draining is a demote for managers and a leave for workers.
    sqlx::query!("update node_removals set step = $2 where node_id = $1", node_id, step).execute(&mut *tx).await?;
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.remove", "cluster")
            .scope_id(Some(cluster_id))
            .resource("node", node_id)
            .meta(json!({ "name": node.name, "blocked_reasons": check.reasons })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, ToSchema)]
pub struct SetMtu {
    /// New overlay MTU for the cluster. Lowering below 1420 is disruptive: networks are recreated.
    pub mtu: i32,
}

/// Changes the cluster's overlay MTU. The plan requires this to be explicit, because every
/// network has to be recreated for it to take effect.
#[utoipa::path(
    operation_id = "clusters_set_mtu",
    post,
    path = "/api/v1/clusters/{cluster_id}/mtu",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id")),
    request_body = SetMtu,
    responses((status = 202, description = "Recorded; every node is told to rebuild its networks"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "cluster.mtu.update", "scope": "cluster"}))),
)]
pub async fn set_mtu(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path(cluster_id): Path<Uuid>,
    ApiJson(req): ApiJson<SetMtu>,
) -> ApiResult<StatusCode> {
    if !(576..=1420).contains(&req.mtu) {
        return Err(ApiError::bad_request("the MTU must be between 576 and 1420"));
    }
    let mut tx = app.pool.begin().await?;
    let changed = sqlx::query!("update clusters set wg_mtu = $2 where id = $1", cluster_id, req.mtu).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found("no such cluster"));
    }
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("cluster.mtu.update", "cluster").scope_id(Some(cluster_id)).meta(json!({ "mtu": req.mtu })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, ToSchema)]
pub struct SetEndpoint {
    /// An address peers should dial instead of the detected public IP, such as `203.0.113.7:51820`.
    pub endpoint: Option<String>,
}

/// Overrides the endpoint a peer publishes, for a node behind NAT or with a port forward.
#[utoipa::path(
    operation_id = "nodes_set_endpoint",
    post,
    path = "/api/v1/clusters/{cluster_id}/nodes/{node_id}/wg-endpoint",
    tag = "cluster-networking",
    params(("cluster_id" = Uuid, Path, description = "Cluster id"), ("node_id" = Uuid, Path, description = "Node id")),
    request_body = SetEndpoint,
    responses((status = 204, description = "Changed"), (status = 400, body = ErrorBody), (status = 404, body = ErrorBody)),
    extensions(("x-permission" = json!({"action": "node.wg.override", "scope": "cluster"}))),
)]
pub async fn set_endpoint(
    State(app): State<AppState>,
    Extension(me): Extension<Authn>,
    Path((cluster_id, node_id)): Path<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<SetEndpoint>,
) -> ApiResult<StatusCode> {
    let endpoint = match req.endpoint.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        None => None,
        Some(value) => {
            if value.parse::<std::net::SocketAddr>().is_err() {
                return Err(ApiError::bad_request("the endpoint must be an address such as `203.0.113.7:51820`"));
            }
            Some(value.to_owned())
        }
    };
    let mut tx = app.pool.begin().await?;
    let changed = sqlx::query!(
        "update nodes set wg_endpoint = $3 where id = $1 and cluster_id = $2 and status not in ('revoked', 'removing')",
        node_id,
        cluster_id,
        endpoint
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found("no such node"));
    }
    audit::record(
        &mut tx,
        &me.actor,
        &Entry::new("node.wg.override", "cluster")
            .scope_id(Some(cluster_id))
            .resource("node", node_id)
            .meta(json!({ "endpoint": endpoint })),
    )
    .await?;
    tx.commit().await?;
    desired::push_cluster(&app, cluster_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
