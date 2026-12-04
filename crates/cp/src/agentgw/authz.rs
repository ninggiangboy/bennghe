// SPDX-License-Identifier: AGPL-3.0-only
//! What an authenticated agent is allowed to say. Kept free of the database and the socket so the
//! whole table can be tested.
//!
//! A node holds the Docker socket of one machine, so a compromised node must not be able to speak
//! for the Swarm (unless it is the leader) or for another cluster.
use bn_proto::agent::envelope::Payload;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Full,
    /// Too old to be driven; it can only be told to update itself.
    UpdateOnly,
}

/// The control plane drives agents on its own protocol version and the one before. `None` means
/// the agent is newer than the control plane.
pub fn support_level(control_plane_major: u32, agent_major: u32) -> Option<Level> {
    if agent_major > control_plane_major {
        None
    } else if control_plane_major - agent_major <= 1 {
        Some(Level::Full)
    } else {
        Some(Level::UpdateOnly)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRole {
    Worker,
    Manager,
    /// The manager the control plane currently regards as Swarm leader.
    Leader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Heartbeat,
    ObservedState,
    Metrics,
    Event,
    JobResult,
    JobLog,
    SwarmJoinTokens,
    /// Handshake messages after the handshake, and messages only the control plane may send.
    Unexpected,
}

pub fn kind(payload: &Payload) -> Kind {
    match payload {
        Payload::Heartbeat(_) => Kind::Heartbeat,
        Payload::ObservedState(_) => Kind::ObservedState,
        Payload::Metrics(_) => Kind::Metrics,
        Payload::Event(_) => Kind::Event,
        Payload::JobResult(_) => Kind::JobResult,
        Payload::JobLog(_) => Kind::JobLog,
        Payload::SwarmJoinTokens(_) => Kind::SwarmJoinTokens,
        Payload::Hello(_)
        | Payload::Challenge(_)
        | Payload::Auth(_)
        | Payload::Welcome(_)
        | Payload::Reject(_)
        | Payload::Enroll(_)
        | Payload::Enrolled(_)
        | Payload::SelfUpdate(_)
        | Payload::Ack(_)
        | Payload::DesiredState(_) => Kind::Unexpected,
    }
}

pub fn allowed(level: Level, role: NodeRole, kind: Kind) -> bool {
    match (level, kind) {
        (_, Kind::Unexpected) => false,
        // The frozen channel: liveness and the outcome of an update, nothing else.
        (Level::UpdateOnly, Kind::Heartbeat | Kind::JobResult) => true,
        (Level::UpdateOnly, _) => false,
        (Level::Full, Kind::SwarmJoinTokens) => role == NodeRole::Leader,
        (Level::Full, _) => true,
    }
}

/// Whether a node may report on a job. Jobs belong to a cluster; updating the agent is also tied
/// to the one node being updated.
pub fn may_report_job(node_id: Uuid, cluster_id: Uuid, job_cluster: Uuid, job_node: Uuid, job_kind: &str) -> bool {
    job_cluster == cluster_id && (job_kind != crate::cluster::rollout::JOB_KIND || job_node == node_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [Kind; 8] = [
        Kind::Heartbeat,
        Kind::ObservedState,
        Kind::Metrics,
        Kind::Event,
        Kind::JobResult,
        Kind::JobLog,
        Kind::SwarmJoinTokens,
        Kind::Unexpected,
    ];

    #[test]
    fn current_and_previous_protocols_are_driven_older_ones_only_updated() {
        assert_eq!(support_level(3, 3), Some(Level::Full));
        assert_eq!(support_level(3, 2), Some(Level::Full));
        assert_eq!(support_level(3, 1), Some(Level::UpdateOnly));
        assert_eq!(support_level(3, 0), Some(Level::UpdateOnly));
        assert_eq!(support_level(3, 4), None);
    }

    #[test]
    fn only_the_leader_may_send_swarm_join_tokens() {
        assert!(allowed(Level::Full, NodeRole::Leader, Kind::SwarmJoinTokens));
        for role in [NodeRole::Worker, NodeRole::Manager] {
            assert!(!allowed(Level::Full, role, Kind::SwarmJoinTokens), "{role:?}");
        }
    }

    #[test]
    fn outdated_agents_may_only_send_liveness_and_job_results() {
        for kind in KINDS {
            let expected = matches!(kind, Kind::Heartbeat | Kind::JobResult);
            assert_eq!(allowed(Level::UpdateOnly, NodeRole::Leader, kind), expected, "{kind:?}");
        }
    }

    #[test]
    fn server_messages_are_never_accepted_from_an_agent() {
        for role in [NodeRole::Worker, NodeRole::Manager, NodeRole::Leader] {
            assert!(!allowed(Level::Full, role, Kind::Unexpected));
        }
        let payload = Payload::DesiredState(Default::default());
        assert_eq!(kind(&payload), Kind::Unexpected);
    }

    #[test]
    fn job_results_stay_inside_their_cluster() {
        let (node, other_node, cluster, other_cluster) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        assert!(may_report_job(node, cluster, cluster, node, "self_update"));
        assert!(!may_report_job(node, cluster, other_cluster, node, "self_update"));
        assert!(!may_report_job(node, cluster, cluster, other_node, "self_update"), "one node cannot finish another's update");
        // Later job kinds may be collected by any node of the same cluster.
        assert!(may_report_job(node, cluster, cluster, other_node, "cron"));
        assert!(!may_report_job(node, cluster, other_cluster, other_node, "cron"));
    }
}
