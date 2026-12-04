// SPDX-License-Identifier: AGPL-3.0-only
//! Agent updates across a cluster: one node at a time, the Swarm leader last, and stop at the
//! first failure so a bad release cannot take down every node.
use bn_proto::agent::{SelfUpdate, envelope::Payload};
use semver::Version;
use serde_json::json;
use uuid::Uuid;

use crate::{
    app::AppState,
    events::{self, Event, kind},
};

pub const JOB_KIND: &str = "self_update";
/// A node that has not reported a result by then counts as failed. The agent's own watchdog gives
/// up after two minutes.
const JOB_TIMEOUT_MINUTES: i32 = 5;

/// Whether the node still needs the target release.
pub fn needs_update(current: &str, target: &str) -> bool {
    match (Version::parse(current), Version::parse(target)) {
        (Ok(current), Ok(target)) => current < target,
        _ => current != target,
    }
}

/// Creates the job for one node unless it already has one in flight.
pub async fn queue(app: &AppState, node_id: Uuid, cluster_id: Uuid, version: &str) -> Result<Option<Uuid>, sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    sqlx::query!("select id from nodes where id = $1 for update", node_id).fetch_one(&mut *tx).await?;
    let busy = sqlx::query_scalar!(
        r#"select exists(select 1 from node_jobs where node_id = $1 and kind = $2 and status in ('queued', 'sent')) as "e!""#,
        node_id,
        JOB_KIND
    )
    .fetch_one(&mut *tx)
    .await?;
    if busy {
        return Ok(None);
    }
    let job = sqlx::query_scalar!(
        "insert into node_jobs (cluster_id, node_id, kind, args) values ($1, $2, $3, $4) returning id",
        cluster_id,
        node_id,
        JOB_KIND,
        json!({ "version": version })
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(job))
}

/// An outdated agent is told to update as soon as it connects, but not again for an hour after
/// that release failed on it, so a bad release cannot restart a node in a loop.
pub async fn queue_for_outdated(app: &AppState, node_id: Uuid, cluster_id: Uuid, version: &str) -> Result<(), sqlx::Error> {
    let failed_recently = sqlx::query_scalar!(
        r#"select exists(select 1 from node_jobs where node_id = $1 and kind = $2 and status = 'failed'
                           and args->>'version' = $3 and finished_at > now() - interval '1 hour') as "e!""#,
        node_id,
        JOB_KIND,
        version
    )
    .fetch_one(&app.pool)
    .await?;
    if !failed_recently {
        queue(app, node_id, cluster_id, version).await?;
    }
    Ok(())
}

/// Sends every unfinished update job of a connected node. The agent ignores repeats.
pub async fn dispatch(app: &AppState, node_id: Uuid) -> Result<(), sqlx::Error> {
    let jobs =
        sqlx::query!("select id, args from node_jobs where node_id = $1 and kind = $2 and status in ('queued', 'sent')", node_id, JOB_KIND)
            .fetch_all(&app.pool)
            .await?;
    for job in jobs {
        let Some(version) = job.args["version"].as_str() else { continue };
        let update =
            SelfUpdate { job_id: job.id.to_string(), version: version.to_owned(), base_url: app.config.agent_release_base.clone() };
        if app.gateway.sessions.send(node_id, Payload::SelfUpdate(update)) {
            sqlx::query!(
                "update node_jobs set status = 'sent', sent_at = coalesce(sent_at, now()) where id = $1 and status = 'queued'",
                job.id
            )
            .execute(&app.pool)
            .await?;
        }
    }
    Ok(())
}

/// Stops a running rollout and records why.
pub async fn fail(app: &AppState, cluster_id: Uuid, reason: &str) -> Result<(), sqlx::Error> {
    let mut tx = app.pool.begin().await?;
    let changed = sqlx::query!(
        "update clusters set agent_rollout_state = 'failed', agent_rollout_error = $2 where id = $1 and agent_rollout_state = 'running'",
        cluster_id,
        reason
    )
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() > 0 {
        events::emit(
            &mut tx,
            Event {
                kind: kind::CLUSTER_AGENT_UPDATE_FAILED,
                project_id: None,
                data: json!({ "cluster_id": cluster_id, "reason": reason }),
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Advances every running rollout by at most one node.
pub async fn tick(app: &AppState) -> Result<(), sqlx::Error> {
    let timed_out = sqlx::query!(
        "update node_jobs set status = 'failed', message = 'timed out waiting for the node', finished_at = now()
          where kind = $1 and status in ('queued', 'sent') and coalesce(sent_at, created_at) < now() - make_interval(mins => $2)
      returning cluster_id",
        JOB_KIND,
        JOB_TIMEOUT_MINUTES
    )
    .fetch_all(&app.pool)
    .await?;
    for job in timed_out {
        fail(app, job.cluster_id, "a node did not report back in time").await?;
    }

    let clusters = sqlx::query!(
        r#"select id, leader_node_id, agent_target_version as "target!" from clusters
            where agent_rollout_state = 'running' and agent_target_version is not null"#
    )
    .fetch_all(&app.pool)
    .await?;
    for cluster in clusters {
        let busy = sqlx::query_scalar!(
            r#"select node_id from node_jobs where cluster_id = $1 and kind = $2 and status in ('queued', 'sent') limit 1"#,
            cluster.id,
            JOB_KIND
        )
        .fetch_optional(&app.pool)
        .await?;
        if let Some(node_id) = busy {
            dispatch(app, node_id).await?;
            continue;
        }
        // Leader last: `id = leader` sorts false before true.
        let nodes = sqlx::query!(
            "select id, agent_version from nodes where cluster_id = $1 and status = 'online'
              order by (id is not distinct from $2), name, id",
            cluster.id,
            cluster.leader_node_id
        )
        .fetch_all(&app.pool)
        .await?;
        match nodes.into_iter().find(|n| needs_update(&n.agent_version, &cluster.target)) {
            Some(next) => {
                queue(app, next.id, cluster.id, &cluster.target).await?;
                dispatch(app, next.id).await?;
            }
            // Offline nodes are updated by a later rollout, or through the update-only channel.
            None => {
                sqlx::query!("update clusters set agent_rollout_state = 'idle' where id = $1", cluster.id).execute(&app.pool).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_older_nodes_need_an_update() {
        assert!(needs_update("0.1.0", "0.2.0"));
        assert!(needs_update("0.2.0-alpha.1", "0.2.0"));
        assert!(!needs_update("0.2.0", "0.2.0"));
        assert!(!needs_update("0.3.0", "0.2.0"), "a rollout never downgrades");
        assert!(needs_update("", "0.2.0"));
    }
}
