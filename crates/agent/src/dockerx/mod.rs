// SPDX-License-Identifier: AGPL-3.0-only
//! The part of the Docker Engine API the agent uses. A trait, so the reconciler can be tested
//! without a Swarm.
mod engine;

use std::{collections::HashMap, future::Future};

pub use engine::DockerEngine;

/// Oldest Docker Engine API the agent supports.
pub const MIN_API_VERSION: (u32, u32) = (1, 44);

/// Only resources carrying this label are ever changed or removed.
pub const MANAGED_LABEL: &str = "bn.managed";
/// Hash of the specification a resource was created or updated from.
pub const HASH_LABEL: &str = "bn.spec-hash";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Network,
    Secret,
    Config,
    Service,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Network => "network",
            Kind::Secret => "secret",
            Kind::Config => "config",
            Kind::Service => "service",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resource {
    pub id: String,
    pub name: String,
    pub managed: bool,
    pub hash: Option<String>,
    pub version: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SwarmView {
    pub active: bool,
    pub node_id: String,
    pub manager: bool,
    pub leader: bool,
    /// The node is draining.
    pub drained: bool,
}

/// A Swarm node as reported by a manager, used for drain progress and safe removal checks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SwarmNode {
    pub id: String,
    pub hostname: String,
    pub address: String,
    pub manager: bool,
    pub drained: bool,
    pub ready: bool,
    pub tasks_running: u32,
    pub leader: bool,
}

/// The join tokens of the Swarm, read only by the leader's agent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JoinTokens {
    pub swarm_id: String,
    pub worker: String,
    pub manager: String,
}

#[derive(Debug, Clone, Default)]
pub struct EngineVersion {
    pub version: String,
    pub api_version: String,
}

#[derive(Debug, Clone, Default)]
pub struct ContainerSample {
    pub running: u32,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Someone else changed the object since it was read. Observe again; do not retry blindly.
    #[error("the object changed since it was read")]
    VersionConflict,
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, EngineError>;

pub struct NetworkDefinition {
    pub name: String,
    pub labels: HashMap<String, String>,
    pub options: HashMap<String, String>,
    pub internal: bool,
    /// The Swarm routing mesh network; only Docker creates it, but the MTU may force a rebuild.
    pub ingress: bool,
}

pub trait Engine: Send + Sync + 'static {
    fn version(&self) -> impl Future<Output = Result<EngineVersion>> + Send;
    fn swarm(&self) -> impl Future<Output = Result<SwarmView>> + Send;
    fn list(&self, kind: Kind) -> impl Future<Output = Result<Vec<Resource>>> + Send;
    fn create_network(&self, network: NetworkDefinition) -> impl Future<Output = Result<()>> + Send;
    fn create_secret(&self, name: &str, data: &[u8], labels: HashMap<String, String>) -> impl Future<Output = Result<()>> + Send;
    fn create_config(&self, name: &str, data: &[u8], labels: HashMap<String, String>) -> impl Future<Output = Result<()>> + Send;
    /// `spec` is a Docker Engine API `ServiceSpec` object.
    fn create_service(&self, spec: serde_json::Value) -> impl Future<Output = Result<()>> + Send;
    fn update_service(&self, id: &str, version: u64, spec: serde_json::Value) -> impl Future<Output = Result<()>> + Send;
    fn remove(&self, kind: Kind, id: &str) -> impl Future<Output = Result<()>> + Send;
    fn sample_containers(&self) -> impl Future<Output = Result<ContainerSample>> + Send;

    // --- Swarm membership (phase 3) ---------------------------------------------------------

    /// Initialises a new Swarm. `listen` is `10.77.0.2:2377`; `address` is the advertised one.
    fn init_swarm(&self, listen: &str, address: &str, overlay_mtu: Option<u32>) -> impl Future<Output = Result<()>> + Send;
    fn join_swarm(&self, listen: &str, address: &str, managers: &[String], token: &str) -> impl Future<Output = Result<()>> + Send;
    fn leave_swarm(&self) -> impl Future<Output = Result<()>> + Send;
    fn set_node_role(&self, node_id: &str, role: &str) -> impl Future<Output = Result<()>> + Send;
    fn set_node_availability(&self, node_id: &str, availability: &str) -> impl Future<Output = Result<()>> + Send;
    /// Nodes and their running tasks, as a manager sees them.
    fn swarm_nodes(&self) -> impl Future<Output = Result<Vec<SwarmNode>>> + Send;
    /// Join tokens and Swarm id; only a manager may ask.
    fn join_tokens(&self) -> impl Future<Output = Result<JoinTokens>> + Send;
    /// Deletes a node record from the Swarm after it has left.
    fn forget_swarm_node(&self, node_id: &str) -> impl Future<Output = Result<()>> + Send;
    /// Puts labels onto a Swarm node (`bn.ready`, `bn.ingress`, ...).
    fn set_node_labels(&self, node_id: &str, labels: HashMap<String, String>) -> impl Future<Output = Result<()>> + Send;
    /// Docker's firewall backend, such as `iptables` or `nftables`.
    fn firewall_backend(&self) -> impl Future<Output = Result<Option<String>>> + Send;
    /// The MTU the `ingress` routing-mesh network currently carries, if any.
    fn ingress_mtu(&self) -> impl Future<Output = Result<Option<String>>> + Send;
    /// Recreates `ingress` with the given MTU. Docker creates it at `swarm init` without one.
    fn recreate_ingress(&self, mtu: u32) -> impl Future<Output = Result<()>> + Send;
}

pub fn api_supported(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= MIN_API_VERSION,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_versions_are_compared_numerically() {
        assert!(api_supported("1.44"));
        assert!(api_supported("1.100"));
        assert!(api_supported("2.0"));
        assert!(!api_supported("1.43"));
        assert!(!api_supported("1.5"));
        assert!(!api_supported(""));
    }
}
