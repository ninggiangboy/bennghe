// SPDX-License-Identifier: AGPL-3.0-only
//! Safe removal of a node: drain, demote, leave, forget.
//!
//! Each step is decided from what the cluster reports, so a node that is offline for a while is
//! still removed correctly when it comes back. Nothing destructive happens before the node has
//! drained and, for a manager, been demoted.
use serde_json::json;
use uuid::Uuid;

use crate::{
    app::AppState,
    desired,
    events::{self, Event, kind},
};

/// How long a drain may take before the removal stops and asks an admin.
pub const DRAIN_TIMEOUT_MINUTES: i32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Drain,
    Demote,
    Leave,
    Forget,
}

impl Step {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "drain" => Step::Drain,
            "demote" => Step::Demote,
            "leave" => Step::Leave,
            "forget" => Step::Forget,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Step::Drain => "drain",
            Step::Demote => "demote",
            Step::Leave => "leave",
            Step::Forget => "forget",
        }
    }
}

/// Where a node stands, so the next step can be chosen without asking the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub step: Step,
    pub role: String,
    pub drained: bool,
    pub swarm_active: bool,
    pub drain_expired: bool,
}

/// The next step, or a reason the removal has to stop.
pub fn next_step(state: &State) -> Result<Step, String> {
    match state.step {
        Step::Drain => {
            if state.drained {
                Ok(if state.role == "manager" { Step::Demote } else { Step::Leave })
            } else if state.drain_expired {
                Err("the drain did not finish within ten minutes; check the tasks on the node".into())
            } else {
                Ok(Step::Drain)
            }
        }
        Step::Demote => {
            if state.role == "manager" {
                Ok(Step::Demote)
            } else {
                Ok(Step::Leave)
            }
        }
        Step::Leave => {
            if state.swarm_active {
                Ok(Step::Leave)
            } else {
                Ok(Step::Forget)
            }
        }
        Step::Forget => Ok(Step::Forget),
    }
}

/// Advances every removal by one step. Called from the node monitor loop.
pub async fn tick(app: &AppState) -> Result<(), sqlx::Error> {
    let rows = sqlx::query!(
        r#"select r.node_id, r.cluster_id, r.step, r.error,
                  n.swarm_role, n.drained, n.swarm_active, n.status,
                  r.drain_deadline < now() as "drain_expired!"
             from node_removals r join nodes n on n.id = r.node_id"#
    )
    .fetch_all(&app.pool)
    .await?;
    for row in rows {
        let Some(step) = Step::parse(&row.step) else { continue };
        let state = State {
            step,
            role: row.swarm_role,
            drained: row.drained,
            swarm_active: row.swarm_active,
            drain_expired: row.drain_expired && row.step == "drain",
        };
        match next_step(&state) {
            Ok(next) if next == step => {
                // Still waiting on the agent; its next report moves this on.
                if row.step == "drain" && row.status != "online" {
                    tracing::info!(node = %row.node_id, "removal waits for an offline node to drain");
                }
            }
            Ok(next) => advance(app, row.node_id, row.cluster_id, step, next).await?,
            Err(reason) => fail(app, row.node_id, row.cluster_id, &reason).await?,
        }
    }
    Ok(())
}

async fn advance(app: &AppState, node_id: Uuid, cluster_id: Uuid, from: Step, to: Step) -> Result<(), sqlx::Error> {
    tracing::info!(node = %node_id, from = from.as_str(), to = to.as_str(), "advancing a node removal");
    match to {
        Step::Drain => {
            // The desired state drains the node; the agent reports back when it is done.
            desired::push(app, node_id).await?;
        }
        Step::Demote => {
            sqlx::query!("update nodes set swarm_role = 'worker' where id = $1", node_id).execute(&app.pool).await?;
            desired::push_cluster(app, cluster_id).await?;
        }
        Step::Leave => {
            desired::push_cluster(app, cluster_id).await?;
        }
        Step::Forget => {
            forget(app, node_id, cluster_id).await?;
        }
    }
    if to != Step::Forget {
        sqlx::query!("update node_removals set step = $2, error = null where node_id = $1", node_id, to.as_str())
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

/// Drops the node from Swarm and from the cluster, keeping the row for its history.
async fn forget(app: &AppState, node_id: Uuid, cluster_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    sqlx::query!(
        "update nodes set status = 'revoked', removed_at = now(), wg_address = null, ready = false
          where id = $1 and status <> 'revoked'",
        node_id
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!("delete from node_removals where node_id = $1", node_id).execute(&mut *tx).await?;
    sqlx::query!("update clusters set leader_node_id = null where id = $1 and leader_node_id = $2", cluster_id, node_id)
        .execute(&mut *tx)
        .await?;
    events::emit(
        &mut tx,
        Event { kind: kind::NODE_SWARM_LEFT, project_id: None, data: json!({ "cluster_id": cluster_id, "node_id": node_id }) },
    )
    .await?;
    tx.commit().await?;
    app.gateway.sessions.disconnect(node_id);
    // The remaining nodes rebuild their peer lists without this one.
    desired::push_cluster(app, cluster_id).await?;
    Ok(())
}

/// Stops the removal with a reason the UI shows. The node stays in the cluster.
async fn fail(app: &AppState, node_id: Uuid, cluster_id: Uuid, reason: &str) -> Result<(), sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    sqlx::query!("update node_removals set error = $2 where node_id = $1", node_id, reason).execute(&mut *tx).await?;
    sqlx::query!("update nodes set status = 'online' where id = $1 and status = 'removing'", node_id).execute(&mut *tx).await?;
    events::emit(
        &mut tx,
        Event {
            kind: kind::NODE_REMOVAL_BLOCKED,
            project_id: None,
            data: json!({ "cluster_id": cluster_id, "node_id": node_id, "reason": reason }),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Stops a removal that is stuck, so the node can return to normal use.
pub async fn cancel(tx: &mut sqlx::PgConnection, node_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!("delete from node_removals where node_id = $1", node_id).execute(&mut *tx).await?;
    sqlx::query!("update nodes set status = 'online', availability = 'active' where id = $1 and status = 'removing'", node_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(step: Step, role: &str, drained: bool, active: bool, expired: bool) -> State {
        State { step, role: role.into(), drained, swarm_active: active, drain_expired: expired }
    }

    #[test]
    fn a_worker_drains_then_leaves_then_is_forgotten() {
        assert_eq!(next_step(&state(Step::Drain, "worker", false, true, false)), Ok(Step::Drain));
        assert_eq!(next_step(&state(Step::Drain, "worker", true, true, false)), Ok(Step::Leave));
        assert_eq!(next_step(&state(Step::Leave, "worker", true, true, false)), Ok(Step::Leave));
        assert_eq!(next_step(&state(Step::Leave, "worker", true, false, false)), Ok(Step::Forget));
    }

    #[test]
    fn a_manager_is_demoted_before_it_leaves() {
        assert_eq!(next_step(&state(Step::Drain, "manager", true, true, false)), Ok(Step::Demote));
        assert_eq!(next_step(&state(Step::Demote, "manager", true, true, false)), Ok(Step::Demote));
        assert_eq!(next_step(&state(Step::Demote, "worker", true, true, false)), Ok(Step::Leave));
    }

    #[test]
    fn a_drain_that_never_finishes_stops_the_removal() {
        let error = next_step(&state(Step::Drain, "worker", false, true, true)).unwrap_err();
        assert!(error.contains("ten minutes"), "{error}");
    }

    #[test]
    fn a_mistyped_step_is_ignored_rather_than_guessed() {
        assert_eq!(Step::parse("forget"), Some(Step::Forget));
        assert_eq!(Step::parse("delete"), None);
    }
}
