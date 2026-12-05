// SPDX-License-Identifier: AGPL-3.0-only
//! Swarm decisions the control plane makes about a cluster: which node initialises, who is a
//! manager, drain and removal. The agent carries the decision out; this module only decides.
pub mod removal;
use std::collections::HashMap;

use bn_proto::agent::{SwarmNodeLabels, swarm_spec};
use ipnet::Ipv4Net;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{audit::Entry, events::kind, netalloc};

/// The first three nodes are managers; Swarm stays usable without a second manager.
pub const INITIAL_MANAGERS: i64 = 3;
/// Nodes that were managers once keep the role when the cluster grows past `INITIAL_MANAGERS`.
pub const MANAGER_FLOOR: i64 = 3;
/// Swarm's control port. Peers dial the manager's overlay address on this port; it is not the
/// WireGuard port, which carries the encrypted mesh itself.
pub const SWARM_PORT: u16 = 2377;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Worker,
    Manager,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Worker => "worker",
            Role::Manager => "manager",
        }
    }
}

/// What a node should be told to do about the Swarm on this pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Membership {
    /// Nothing to do.
    None,
    /// The node has no address yet; the control plane has nothing to say.
    Unassigned,
    /// Initialise the first Swarm.
    Init,
    /// Join as a worker or manager; `managers` is empty when none is reachable yet.
    Join {
        role: Role,
        managers: Vec<String>,
    },
    /// Change role in place.
    Promote,
    Demote,
    Drain,
    Activate,
    Leave,
}

/// The role a node should hold, given how many managers the cluster has.
pub fn next_role(current: Role, managers: i64) -> Role {
    if current == Role::Manager || managers < INITIAL_MANAGERS { Role::Manager } else { Role::Worker }
}

/// Whether promoting one more manager would make the count even, which the UI warns about.
pub fn even_manager_warning(managers: i64) -> bool {
    managers % 2 == 0 && managers > 0
}

/// Manager endpoints a joining node can reach: the WireGuard address on Swarm's control port.
/// Accepts either `10.77.0.1/24` or a bare `10.77.0.1`.
pub fn manager_address(address: &str, port: u16) -> Option<String> {
    let host = address.split('/').next()?.trim();
    let ip: std::net::Ipv4Addr = host.parse().ok()?;
    Some(format!("{ip}:{port}"))
}

/// The plan for one node, from its stored address, role and Swarm state.
pub fn membership(node: &NodeState, cluster: &ClusterState) -> Membership {
    let Some(address) = &node.wg_address else { return Membership::Unassigned };
    let desired_role = next_role(node.role, cluster.managers);
    if cluster.swarm_id.is_none() {
        return if node.is_first {
            Membership::Init
        } else {
            Membership::Join { role: desired_role, managers: cluster.manager_addresses() }
        };
    }
    if !node.swarm_active {
        // Leaving a drained node alone until an admin activates it avoids fighting the drain.
        return Membership::Join { role: desired_role, managers: cluster.manager_addresses() };
    }
    if node.leaving {
        return Membership::Leave;
    }
    // An admin drain is wanted even before the agent has confirmed it; a drain the agent reports
    // without one was set on the node itself.
    if node.admin_drain || node.drained {
        return Membership::Drain;
    }
    if desired_role != node.role {
        return if desired_role == Role::Manager { Membership::Promote } else { Membership::Demote };
    }
    let _ = address;
    Membership::None
}

/// One node as the control plane sees it, for the membership decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeState {
    pub id: Uuid,
    pub wg_address: Option<String>,
    pub role: Role,
    pub swarm_active: bool,
    pub drained: bool,
    pub admin_drain: bool,
    pub leaving: bool,
    /// The agent confirmed every readiness condition; services may be scheduled here.
    pub ready: bool,
    /// An admin marked this node for ingress or build work (phase 4 and 5 use them).
    pub ingress: bool,
    pub build: bool,
    /// The node the control plane picked to initialise the Swarm.
    pub is_first: bool,
}

impl NodeState {
    /// The first online node with an address initialises the Swarm.
    pub fn is_first_of(nodes: &[NodeState]) -> bool {
        nodes.iter().filter(|n| n.wg_address.is_some()).min_by_key(|n| n.id).map(|n| n.id) == nodes.iter().map(|n| n.id).min()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClusterState {
    pub swarm_id: Option<String>,
    pub managers: i64,
    /// Manager endpoints, in a stable order so the desired state does not change every pass.
    pub managers_by_address: Vec<String>,
}

impl ClusterState {
    pub fn manager_addresses(&self) -> Vec<String> {
        self.managers_by_address.clone()
    }
}

/// Reads the nodes of a cluster into the shape the decision functions take.
pub async fn load_nodes(pool: &PgPool, cluster_id: Uuid) -> Result<Vec<NodeState>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"select id, wg_address, swarm_role, swarm_active, drained, availability, status, removed_at, ready, ingress, build
             from nodes where cluster_id = $1 and status <> 'revoked' and removed_at is null
             order by id"#,
        cluster_id
    )
    .fetch_all(pool)
    .await?;
    // The node with the lowest overlay address is the one that initialises the Swarm. Addresses
    // are allocated in join order, so this is stable across restarts and independent of the
    // random UUIDs.
    let first = rows.iter().filter_map(|r| r.wg_address.as_ref().map(|a| (a, r.id))).min().map(|(_, id)| id);
    Ok(rows
        .into_iter()
        .map(|r| NodeState {
            id: r.id,
            wg_address: r.wg_address,
            role: if r.swarm_role == "manager" { Role::Manager } else { Role::Worker },
            swarm_active: r.swarm_active,
            drained: r.drained,
            admin_drain: r.availability == "drain",
            leaving: r.status == "removing",
            ready: r.ready,
            ingress: r.ingress,
            build: r.build,
            is_first: Some(r.id) == first,
        })
        .collect())
}

pub async fn load_cluster(pool: &PgPool, cluster_id: Uuid) -> Result<ClusterState, sqlx::Error> {
    let row = sqlx::query!("select swarm_id from clusters where id = $1", cluster_id)
        .fetch_optional(pool)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let managers = sqlx::query!(
        r#"select wg_address from nodes
            where cluster_id = $1 and swarm_role = 'manager' and status <> 'revoked' and removed_at is null"#,
        cluster_id
    )
    .fetch_all(pool)
    .await?;
    let mut addresses: Vec<String> = managers
        .into_iter()
        // Swarm's control port, not the WireGuard port; they are different protocols.
        .filter_map(|m| m.wg_address.and_then(|a| manager_address(&a, SWARM_PORT)))
        .collect();
    addresses.sort();
    let managers = i64::try_from(addresses.len()).unwrap_or(0);
    Ok(ClusterState { swarm_id: row.swarm_id, managers, managers_by_address: addresses })
}

/// Stored join tokens, decrypted only to be put into a signed desired state.
pub struct Tokens {
    pub worker: String,
    pub manager: String,
}

/// The labels a Swarm node carries. `bn.ready` comes from the agent's readiness gate; the other
/// two say what the admin asked the node to do. Services target `bn.ready`.
pub fn node_labels(node: &NodeState) -> HashMap<String, String> {
    HashMap::from([
        ("bn.ready".to_owned(), node.ready.to_string()),
        ("bn.manager".to_owned(), (node.role == Role::Manager).to_string()),
        ("bn.ingress".to_owned(), node.ingress.to_string()),
        ("bn.build".to_owned(), node.build.to_string()),
        ("bn.node".to_owned(), node.id.to_string()),
    ])
}

/// The `SwarmNodeLabels` entries for every node of a cluster, applied by the leader's agent.
pub fn label_updates(nodes: &[(Uuid, HashMap<String, String>)]) -> Vec<SwarmNodeLabels> {
    nodes.iter().map(|(id, labels)| SwarmNodeLabels { node_id: id.to_string(), labels: labels.clone() }).collect()
}

/// The action name for the audit log and events of a membership change.
pub fn audit_action(membership: &Membership) -> Option<&'static str> {
    match membership {
        Membership::Init => Some("node.swarm.init"),
        Membership::Join { .. } => Some("node.swarm.join"),
        Membership::Promote => Some("node.swarm.promote"),
        Membership::Demote => Some("node.swarm.demote"),
        Membership::Drain => Some("node.swarm.drain"),
        Membership::Activate => Some("node.swarm.activate"),
        Membership::Leave => Some("node.swarm.leave"),
        Membership::None | Membership::Unassigned => None,
    }
}

pub fn membership_action(membership: &Membership) -> swarm_spec::Action {
    match membership {
        Membership::None | Membership::Unassigned => swarm_spec::Action::Unspecified,
        Membership::Init => swarm_spec::Action::Init,
        Membership::Join { .. } => swarm_spec::Action::Join,
        Membership::Promote => swarm_spec::Action::Promote,
        Membership::Demote => swarm_spec::Action::Demote,
        Membership::Drain => swarm_spec::Action::Drain,
        Membership::Activate => swarm_spec::Action::Activate,
        Membership::Leave => swarm_spec::Action::Leave,
    }
}

/// Emits the events a membership change deserves. Called inside the caller's transaction.
pub async fn emit(conn: &mut PgConnection, cluster_id: Uuid, node: Uuid, membership: &Membership) -> Result<(), sqlx::Error> {
    let Some(action) = audit_action(membership) else { return Ok(()) };
    crate::events::emit(
        conn,
        crate::events::Event {
            kind: match membership {
                Membership::Init | Membership::Join { .. } => kind::NODE_SWARM_JOINED,
                Membership::Leave => kind::NODE_SWARM_LEFT,
                _ => kind::NODE_SWARM_ROLE,
            },
            project_id: None,
            data: json!({ "cluster_id": cluster_id, "node_id": node, "change": action }),
        },
    )
    .await
}

/// Audit metadata for a membership change, so the log line explains itself.
pub fn audit_entry<'a>(action: &'a str, cluster_id: Uuid, node: Uuid) -> Entry<'a> {
    Entry::new(action, "cluster").scope_id(Some(cluster_id)).resource("node", node)
}

/// The subnet a cluster owns, allocating one on first use if a pre-phase-3 row lacks it.
pub async fn ensure_subnet(pool: &PgPool, cluster_id: Uuid) -> Result<Ipv4Net, sqlx::Error> {
    if let Some(subnet) = netalloc::subnet_of(&mut *pool.acquire().await?, cluster_id).await? {
        return Ok(subnet);
    }
    let mut tx = pool.begin().await?;
    let subnet = netalloc::allocate_subnet(&mut tx).await?;
    sqlx::query!("update clusters set wg_subnet = $2 where id = $1", cluster_id, subnet.to_string()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(subnet)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: Role, address: &str) -> NodeState {
        NodeState {
            id: Uuid::new_v4(),
            wg_address: Some(address.into()),
            role,
            swarm_active: true,
            drained: false,
            admin_drain: false,
            leaving: false,
            ready: true,
            ingress: false,
            build: false,
            is_first: false,
        }
    }

    fn cluster(managers: i64) -> ClusterState {
        ClusterState { swarm_id: Some("swarm".into()), managers, managers_by_address: vec!["10.77.0.1:2377".into()] }
    }

    #[test]
    fn the_first_three_nodes_become_managers_and_later_ones_do_not() {
        assert_eq!(next_role(Role::Worker, 0), Role::Manager);
        assert_eq!(next_role(Role::Worker, 2), Role::Manager);
        assert_eq!(next_role(Role::Worker, 3), Role::Worker);
        assert_eq!(next_role(Role::Manager, 9), Role::Manager, "a manager is never demoted by growth");
    }

    #[test]
    fn an_even_manager_count_is_warned_about() {
        assert!(even_manager_warning(2));
        assert!(!even_manager_warning(3));
        assert!(!even_manager_warning(0));
    }

    #[test]
    fn manager_endpoints_use_the_wireguard_address() {
        assert_eq!(manager_address("10.77.0.1/24", 2377).as_deref(), Some("10.77.0.1:2377"));
        assert_eq!(manager_address("10.77.0.9", 2377).as_deref(), Some("10.77.0.9:2377"));
        assert_eq!(manager_address("nonsense", 2377), None);
    }

    #[test]
    fn a_node_without_an_address_is_told_nothing() {
        let mut n = node(Role::Worker, "10.77.0.2/24");
        n.wg_address = None;
        assert_eq!(membership(&n, &cluster(1)), Membership::Unassigned);
    }

    #[test]
    fn a_fresh_cluster_initialises_on_the_first_node_and_joins_on_the_rest() {
        let mut c = cluster(0);
        c.swarm_id = None;
        let mut first = node(Role::Worker, "10.77.0.1/24");
        first.is_first = true;
        assert_eq!(membership(&first, &c), Membership::Init);
        let other = node(Role::Worker, "10.77.0.2/24");
        assert_eq!(membership(&other, &c), Membership::Join { role: Role::Manager, managers: c.manager_addresses() });
        assert_eq!(membership(&other, &cluster(3)), Membership::None);
    }

    #[test]
    fn roles_and_drain_follow_the_decision_not_the_node() {
        let n = node(Role::Worker, "10.77.0.3/24");
        assert_eq!(membership(&n, &cluster(1)), Membership::Promote);
        assert_eq!(membership(&n, &cluster(3)), Membership::None);

        let mut drained = n.clone();
        drained.drained = true;
        assert_eq!(membership(&drained, &cluster(3)), Membership::Drain);

        let mut admin = n.clone();
        admin.admin_drain = true;
        assert_eq!(membership(&admin, &cluster(1)), Membership::Drain, "an admin drain is applied even before the role would change");

        let mut leaving = n;
        leaving.leaving = true;
        assert_eq!(membership(&leaving, &cluster(3)), Membership::Leave);
    }

    #[test]
    fn an_inactive_node_rejoins_before_any_role_change() {
        let mut n = node(Role::Worker, "10.77.0.9/24");
        n.swarm_active = false;
        assert_eq!(membership(&n, &cluster(3)), Membership::Join { role: Role::Worker, managers: cluster(3).manager_addresses() });
    }

    #[test]
    fn readiness_and_manager_labels_are_derived_from_the_node() {
        let mut manager = node(Role::Manager, "10.77.0.1/24");
        assert_eq!(node_labels(&manager)["bn.manager"], "true");
        assert_eq!(node_labels(&manager)["bn.ready"], "true");
        manager.ready = false;
        manager.ingress = true;
        let labels = node_labels(&manager);
        assert_eq!(labels["bn.ready"], "false");
        assert_eq!(labels["bn.ingress"], "true");
        assert_eq!(labels["bn.build"], "false");
        let updates = label_updates(&[(manager.id, labels)]);
        assert_eq!(updates[0].node_id, manager.id.to_string());
    }
}
