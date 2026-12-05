// SPDX-License-Identifier: AGPL-3.0-only
//! Builds and signs the desired state of one node.
//!
//! The revision only moves forward and only when the content changes, so an agent can refuse
//! anything older than what it already applied. A new control plane epoch (restore from backup)
//! restarts that comparison and puts agents on hold until an admin confirms.
//!
//! Everything the node needs to reach the mesh and the Swarm is assembled here, from one read of
//! the cluster, so a peer list and the join token can never describe different nodes.
use std::collections::HashMap;

use bn_proto::{
    agent::{
        ClusterSpec, DesiredState, FirewallSpec, NetworkSpec, NodeSpec, SignedDesiredState, SwarmNodeLabels, SwarmSpec, WireguardPeer,
        WireguardSpec,
    },
    auth::desired_state_message,
};
use ed25519_dalek::Signer;
use ipnet::Ipv4Net;
use prost::Message;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    app::AppState,
    secrets::Identity,
    swarmctl::{self, ClusterState, Membership, NodeState, Role},
    util::sha256,
};

/// Ports Swarm needs on the overlay, opened on `bn-wg0`.
pub const SWARM_PORTS: &[&str] = &["2377/tcp", "7946/tcp", "7946/udp", "4789/udp"];
/// Ports the platform publishes to the internet. Traefik is the only public entry point.
pub const TRAEFIK_PORTS: &[&str] = &["80/tcp", "443/tcp"];

/// The default MTU a cluster gets; an admin can lower it when a provider's path is smaller.
pub const DEFAULT_MTU: u32 = 1420;
pub const DEFAULT_WG_PORT: u16 = 51820;
#[derive(Debug, Clone)]
pub struct Peer {
    pub node_id: Uuid,
    pub public_key: String,
    pub endpoint: String,
    pub address: String,
}

/// Everything one build pass needs, read once.
#[derive(Debug, Clone, Default)]
pub struct ClusterInputs {
    pub nodes: Vec<NodeState>,
    pub peers: Vec<Peer>,
    pub cluster: Option<ClusterState>,
    pub mtu: u32,
    pub wg_port: u16,
    /// `(worker, manager)` join tokens, decrypted for this build only.
    pub tokens: Option<(String, String)>,
}

/// The row facts a cluster contributes to a build.
pub async fn inputs(pool: &PgPool, app: Option<&AppState>, cluster_id: Uuid) -> Result<ClusterInputs, sqlx::Error> {
    let row = sqlx::query!("select wg_mtu, wg_port from clusters where id = $1", cluster_id).fetch_optional(pool).await?;
    let Some(row) = row else { return Ok(ClusterInputs::default()) };
    let nodes = swarmctl::load_nodes(pool, cluster_id).await?;
    let peers = sqlx::query!(
        r#"select id, wg_public_key, wg_address, wg_endpoint, public_ip from nodes
            where cluster_id = $1 and status <> 'revoked' and removed_at is null and wg_public_key is not null"#,
        cluster_id
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .filter_map(|r| {
        let address = r.wg_address?;
        let public_key = r.wg_public_key?;
        let address = address.split('/').next()?.to_owned();
        let endpoint = r.wg_endpoint.or_else(|| {
            let ip = r.public_ip?;
            let port = u16::try_from(row.wg_port).unwrap_or(DEFAULT_WG_PORT);
            Some(format!("{ip}:{port}"))
        })?;
        Some(Peer { node_id: r.id, public_key, endpoint, address })
    })
    .collect();
    let cluster = swarmctl::load_cluster(pool, cluster_id).await?;
    let tokens = match app {
        Some(app) => tokens(pool, app, cluster_id).await?,
        None => None,
    };
    Ok(ClusterInputs {
        nodes,
        peers,
        cluster: Some(cluster),
        mtu: u32::try_from(row.wg_mtu).unwrap_or(DEFAULT_MTU),
        wg_port: u16::try_from(row.wg_port).unwrap_or(DEFAULT_WG_PORT),
        tokens,
    })
}

/// Decrypts the stored join tokens. `None` until the leader's agent has reported them.
pub async fn tokens(pool: &PgPool, app: &AppState, cluster_id: Uuid) -> Result<Option<(String, String)>, sqlx::Error> {
    let row = sqlx::query!("select swarm_token_key_id, swarm_worker_token, swarm_manager_token from clusters where id = $1", cluster_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let (Some(key_id), Some(worker), Some(manager)) = (row.swarm_token_key_id, row.swarm_worker_token, row.swarm_manager_token) else {
        return Ok(None);
    };
    let aad = format!("clusters:swarm_tokens:{cluster_id}");
    let Ok(worker) = app.secrets.open(&key_id, &aad, &worker) else { return Ok(None) };
    let Ok(manager) = app.secrets.open(&key_id, &aad, &manager) else { return Ok(None) };
    Ok(Some((String::from_utf8_lossy(&worker).into_owned(), String::from_utf8_lossy(&manager).into_owned())))
}

/// Returns `None` for unknown or revoked nodes: they get no instructions at all.
pub async fn build(pool: &PgPool, identity: &Identity, node_id: Uuid) -> Result<Option<SignedDesiredState>, sqlx::Error> {
    build_with(pool, identity, None, node_id).await
}

pub async fn build_with(
    pool: &PgPool,
    identity: &Identity,
    app: Option<&AppState>,
    node_id: Uuid,
) -> Result<Option<SignedDesiredState>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The row lock keeps concurrent builds from handing out the same revision twice.
    let Some(node) = sqlx::query!(
        "select cluster_id, swarm_role, adopted_epoch, desired_revision, desired_hash from nodes
          where id = $1 and status <> 'revoked' for update",
        node_id
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };

    let inputs = inputs(pool, app, node.cluster_id).await?;
    let Some(me) = inputs.nodes.iter().find(|n| n.id == node_id).cloned() else {
        // The node left the cluster between the two reads.
        return Ok(None);
    };
    let cluster = inputs.cluster.clone().unwrap_or_default();
    let spec = NodeSpec {
        files: Vec::new(),
        wireguard: wireguard(&inputs, &me),
        firewall: Some(firewall(&inputs)),
        swarm: Some(swarm(&inputs, &me, &cluster, node.swarm_role == "manager")),
        registry_host: String::new(),
        registry_ca: Vec::new(),
    };

    // Workers get no cluster section at all, which tells them to leave Swarm resources alone.
    let mut state = DesiredState {
        node_id: node_id.to_string(),
        cluster_id: node.cluster_id.to_string(),
        cp_epoch: identity.epoch.to_string(),
        revision: 0,
        adoption_confirmed: node.adopted_epoch == identity.epoch,
        node: Some(spec),
        cluster: (node.swarm_role == "manager").then(|| cluster_spec(&inputs)),
    };

    let hash = sha256(&state.encode_to_vec());
    let mut revision = node.desired_revision;
    if node.desired_hash.as_deref() != Some(hash.as_slice()) {
        revision += 1;
        sqlx::query!("update nodes set desired_revision = $2, desired_hash = $3 where id = $1", node_id, revision, hash)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    state.revision = revision.unsigned_abs();
    Ok(Some(sign(identity, &state)))
}

/// The WireGuard section: this node's address plus a peer entry for every other node.
pub fn wireguard(inputs: &ClusterInputs, me: &NodeState) -> Option<WireguardSpec> {
    let address = me.wg_address.as_ref()?;
    let mut peers: Vec<WireguardPeer> = inputs
        .peers
        .iter()
        .filter(|p| p.node_id != me.id)
        .map(|p| WireguardPeer {
            public_key: p.public_key.clone(),
            endpoint: p.endpoint.clone(),
            allowed_ips: vec![format!("{}/32", p.address)],
            // A node behind NAT stays reachable without an inbound port.
            keepalive: true,
        })
        .collect();
    peers.sort_by(|a, b| a.allowed_ips.cmp(&b.allowed_ips));
    Some(WireguardSpec {
        interface: "bn-wg0".into(),
        address: address.clone(),
        mtu: i32::try_from(inputs.mtu).unwrap_or(DEFAULT_MTU as i32),
        listen_port: i32::from(inputs.wg_port),
        peers,
        required_mtu: i32::try_from(inputs.mtu).unwrap_or(DEFAULT_MTU as i32),
    })
}

fn firewall(inputs: &ClusterInputs) -> FirewallSpec {
    let mut public: Vec<String> = TRAEFIK_PORTS.iter().map(|p| (*p).to_owned()).collect();
    public.sort();
    FirewallSpec {
        overlay_ports: SWARM_PORTS.iter().map(|p| (*p).to_owned()).collect(),
        wireguard_port: i32::from(inputs.wg_port),
        public_ports: public,
        // Database ports opened by an admin join this list in phase 7.
        public_extra_ports: Vec::new(),
    }
}

fn swarm(inputs: &ClusterInputs, me: &NodeState, cluster: &ClusterState, manager: bool) -> SwarmSpec {
    let membership = swarmctl::membership(me, cluster);
    let role = match swarmctl::next_role(me.role, cluster.managers) {
        Role::Manager => bn_proto::agent::swarm_spec::Role::Manager as i32,
        Role::Worker => bn_proto::agent::swarm_spec::Role::Worker as i32,
    };
    let (join_token, managers) = match &membership {
        Membership::Join { role, managers } => {
            let token = match (&inputs.tokens, role) {
                (Some((_, manager_token)), Role::Manager) => manager_token.clone(),
                (Some((worker_token, _)), Role::Worker) => worker_token.clone(),
                (None, _) => String::new(),
            };
            (token, managers.clone())
        }
        _ => (String::new(), cluster.manager_addresses()),
    };
    let _ = manager;
    SwarmSpec {
        action: swarmctl::membership_action(&membership) as i32,
        role,
        advertise_address: me.wg_address.clone().unwrap_or_default(),
        join_token,
        manager_addresses: managers,
        should_init: me.is_first,
        admin_drain: me.admin_drain,
        overlay_mtu: i32::try_from(inputs.mtu).unwrap_or(DEFAULT_MTU as i32),
    }
}

/// Cluster-wide state, applied only by the leader's agent. Networks and services arrive in later
/// phases; the node labels are what makes the readiness gate useful now.
fn cluster_spec(inputs: &ClusterInputs) -> ClusterSpec {
    ClusterSpec {
        networks: platform_networks(inputs.mtu),
        secrets: Vec::new(),
        configs: Vec::new(),
        services: Vec::new(),
        node_labels: node_label_updates(inputs),
        forget_node_ids: Vec::new(),
        overlay_mtu: i32::try_from(inputs.mtu).unwrap_or(DEFAULT_MTU as i32),
    }
}

/// Networks the platform owns in every cluster: `bn-system` carries the ingress and the
/// control-plane-facing helpers. The MTU is explicit here as well as in `daemon.json`, so a
/// network created before that setting was in place is still rebuilt correctly.
pub fn platform_networks(mtu: u32) -> Vec<NetworkSpec> {
    vec![NetworkSpec {
        name: "bn-system".into(),
        labels: HashMap::new(),
        options: HashMap::from([("com.docker.network.driver.mtu".to_owned(), mtu.to_string())]),
        internal: false,
    }]
}

/// Labels the leader puts on Swarm nodes: readiness, role and what the node is for.
pub fn node_label_updates(inputs: &ClusterInputs) -> Vec<SwarmNodeLabels> {
    inputs.nodes.iter().map(|n| SwarmNodeLabels { node_id: n.id.to_string(), labels: swarmctl::node_labels(n) }).collect()
}

/// The subnet of the cluster, for the UI and the peer list.
pub fn subnet(text: Option<&str>) -> Option<Ipv4Net> {
    text.and_then(|s| s.parse().ok())
}

pub fn sign(identity: &Identity, state: &DesiredState) -> SignedDesiredState {
    let encoded = state.encode_to_vec();
    let signature = identity.signing_key.sign(&desired_state_message(&encoded)).to_bytes().to_vec();
    SignedDesiredState { state: encoded, signature }
}

/// Sends the current desired state to a connected node. Does nothing when it is offline: it
/// receives the state on its next connection.
pub async fn push(app: &AppState, node_id: Uuid) -> Result<(), sqlx::Error> {
    if let Some(signed) = build_with(&app.pool, &app.identity, Some(app), node_id).await? {
        app.gateway.sessions.send(node_id, bn_proto::agent::envelope::Payload::DesiredState(signed));
    }
    Ok(())
}

/// Rebuilds every node of a cluster after a change that affects more than one node, such as a new
/// peer, a new manager or a removal.
pub async fn push_cluster(app: &AppState, cluster_id: Uuid) -> Result<(), sqlx::Error> {
    let nodes: Vec<Uuid> =
        sqlx::query_scalar!("select id from nodes where cluster_id = $1 and status <> 'revoked'", cluster_id).fetch_all(&app.pool).await?;
    for node in nodes {
        push(app, node).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: Uuid, address: &str, role: Role) -> NodeState {
        NodeState {
            id,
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

    fn inputs(nodes: Vec<(NodeState, &str)>) -> ClusterInputs {
        let nodes = nodes.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        let peers = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                Some(Peer {
                    node_id: n.id,
                    public_key: format!("KEY{i}"),
                    endpoint: format!("203.0.113.{i}:51820"),
                    address: n.wg_address.clone()?.split('/').next()?.to_owned(),
                })
            })
            .collect();
        ClusterInputs {
            nodes,
            peers,
            cluster: Some(ClusterState { swarm_id: Some("s".into()), managers: 1, managers_by_address: vec![] }),
            mtu: 1420,
            wg_port: 51820,
            tokens: None,
        }
    }

    #[test]
    fn a_peer_entry_exists_for_every_other_node_and_only_those() {
        let a = node(Uuid::new_v4(), "10.77.0.1/24", Role::Manager);
        let b = node(Uuid::new_v4(), "10.77.0.2/24", Role::Worker);
        let inputs = inputs(vec![(a.clone(), "a"), (b.clone(), "b")]);
        let spec = wireguard(&inputs, &a).unwrap();
        assert_eq!(spec.address, "10.77.0.1/24");
        assert_eq!(spec.peers.len(), 1);
        assert_eq!(spec.peers[0].allowed_ips, ["10.77.0.2/32"]);
        assert!(spec.peers[0].keepalive);
        assert_eq!(spec.mtu, 1420);
        assert_eq!(spec.listen_port, 51820);
    }

    #[test]
    fn a_node_without_an_address_gets_no_wireguard_section() {
        let mut a = node(Uuid::new_v4(), "10.77.0.1/24", Role::Worker);
        a.wg_address = None;
        assert!(wireguard(&inputs(vec![(a.clone(), "a")]), &a).is_none());
    }

    #[test]
    fn the_firewall_opens_traefik_swarm_and_wireguard_only() {
        let spec = firewall(&inputs(vec![]));
        let mut expected = ["80/tcp".to_owned(), "443/tcp".to_owned()];
        expected.sort();
        assert_eq!(spec.public_ports, expected);
        assert!(spec.overlay_ports.iter().any(|p| p == "2377/tcp"));
        assert_eq!(spec.wireguard_port, 51820);
        assert!(spec.public_extra_ports.is_empty());
    }

    #[test]
    fn a_joining_node_without_tokens_gets_an_empty_one_rather_than_a_stale_secret() {
        let a = node(Uuid::new_v4(), "10.77.0.1/24", Role::Worker);
        let mut inputs = inputs(vec![(a.clone(), "a")]);
        inputs.cluster = Some(ClusterState { swarm_id: None, managers: 0, managers_by_address: vec!["10.77.0.1:2377".into()] });
        inputs.tokens = None;
        let spec = swarm(&inputs, &a, inputs.cluster.as_ref().unwrap(), false);
        assert_eq!(spec.action, bn_proto::agent::swarm_spec::Action::Join as i32);
        assert!(spec.join_token.is_empty());
        assert_eq!(spec.role, bn_proto::agent::swarm_spec::Role::Manager as i32);

        inputs.tokens = Some(("W".into(), "M".into()));
        let spec = swarm(&inputs, &a, inputs.cluster.as_ref().unwrap(), false);
        assert_eq!(spec.join_token, "M", "a manager uses the manager token");
    }

    #[test]
    fn every_manager_network_list_has_bn_system_with_the_cluster_mtu() {
        let networks = platform_networks(1380);
        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].name, "bn-system");
        assert_eq!(networks[0].options["com.docker.network.driver.mtu"], "1380");
        assert!(!networks[0].internal);
    }

    #[test]
    fn only_the_leader_labelling_payload_names_every_node() {
        let a = node(Uuid::new_v4(), "10.77.0.1/24", Role::Manager);
        let b = node(Uuid::new_v4(), "10.77.0.2/24", Role::Worker);
        let inputs = inputs(vec![(a.clone(), "a"), (b.clone(), "b")]);
        let labels = cluster_spec(&inputs).node_labels;
        assert_eq!(labels.len(), 2);
        assert!(labels.iter().any(|l| l.node_id == a.id.to_string() && l.labels["bn.ready"] == "true"));
        assert!(labels.iter().any(|l| l.node_id == b.id.to_string() && l.labels["bn.manager"] == "false"));
        assert_eq!(cluster_spec(&inputs).overlay_mtu, 1420);
    }

    #[test]
    fn a_subnet_text_parses_or_is_ignored() {
        assert_eq!(subnet(Some("10.77.0.0/24")), Some("10.77.0.0/24".parse().unwrap()));
        assert_eq!(subnet(None), None);
    }
}
