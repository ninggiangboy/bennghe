// SPDX-License-Identifier: AGPL-3.0-only
//! `Engine` on the local Docker socket through `bollard`.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bollard::{
    Docker,
    models::{ConfigSpec, LocalNodeState, NetworkCreateRequest, SecretSpec, ServiceSpec},
    query_parameters::{StatsOptions, UpdateServiceOptions},
};
use futures_util::StreamExt;
use tokio::sync::OnceCell;

use super::{
    ContainerSample, Engine, EngineError, EngineVersion, HASH_LABEL, Kind, MANAGED_LABEL, NetworkDefinition, Resource, Result, SwarmView,
};

/// Containers sampled per round; beyond this the CPU and memory totals are a lower bound.
const MAX_SAMPLED_CONTAINERS: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub struct DockerEngine {
    client: Arc<OnceCell<Docker>>,
    /// Previous CPU counters per container, to turn totals into a percentage.
    cpu: Arc<Mutex<HashMap<String, (u64, u64)>>>,
}

fn other(e: impl std::fmt::Display) -> EngineError {
    EngineError::Other(e.to_string())
}

async fn call<T>(future: impl std::future::Future<Output = std::result::Result<T, bollard::errors::Error>>) -> Result<T> {
    match tokio::time::timeout(TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => {
            let text = e.to_string();
            if text.contains("update out of sequence") { Err(EngineError::VersionConflict) } else { Err(other(text)) }
        }
        Err(_) => Err(other("the Docker Engine did not answer in time")),
    }
}

fn resource(id: Option<String>, name: Option<String>, labels: Option<HashMap<String, String>>, version: Option<u64>) -> Resource {
    let labels = labels.unwrap_or_default();
    Resource {
        id: id.unwrap_or_default(),
        name: name.unwrap_or_default(),
        managed: labels.get(MANAGED_LABEL).is_some_and(|v| v == "true"),
        hash: labels.get(HASH_LABEL).cloned(),
        version: version.unwrap_or_default(),
    }
}

impl DockerEngine {
    /// Connects on first use and agrees on an API version, so a stopped Docker daemon does not
    /// stop the agent from starting.
    async fn docker(&self) -> Result<&Docker> {
        self.client
            .get_or_try_init(|| async {
                let docker = Docker::connect_with_unix_defaults().map_err(other)?;
                call(docker.negotiate_version()).await
            })
            .await
    }
}

impl Engine for DockerEngine {
    async fn version(&self) -> Result<EngineVersion> {
        let v = call(self.docker().await?.version()).await?;
        Ok(EngineVersion { version: v.version.unwrap_or_default(), api_version: v.api_version.unwrap_or_default() })
    }

    async fn swarm(&self) -> Result<SwarmView> {
        let docker = self.docker().await?;
        let info = call(docker.info()).await?;
        let Some(swarm) = info.swarm else { return Ok(SwarmView::default()) };
        let active = swarm.local_node_state == Some(LocalNodeState::ACTIVE);
        let manager = active && swarm.control_available.unwrap_or(false);
        let node_id = swarm.node_id.unwrap_or_default();
        let leader =
            if manager { call(docker.inspect_node(&node_id)).await?.manager_status.and_then(|m| m.leader).unwrap_or(false) } else { false };
        Ok(SwarmView { active, node_id, manager, leader })
    }

    async fn list(&self, kind: Kind) -> Result<Vec<Resource>> {
        let docker = self.docker().await?;
        Ok(match kind {
            Kind::Network => call(docker.list_networks(None))
                .await?
                .into_iter()
                // Only Swarm-wide networks belong to the cluster reconciler.
                .filter(|n| n.scope.as_deref() == Some("swarm"))
                .map(|n| resource(n.id, n.name, n.labels, None))
                .collect(),
            Kind::Secret => call(docker.list_secrets(None))
                .await?
                .into_iter()
                .map(|s| {
                    let version = s.version.and_then(|v| v.index);
                    let spec = s.spec.unwrap_or_default();
                    resource(s.id, spec.name, spec.labels, version)
                })
                .collect(),
            Kind::Config => call(docker.list_configs(None))
                .await?
                .into_iter()
                .map(|c| {
                    let version = c.version.and_then(|v| v.index);
                    let spec = c.spec.unwrap_or_default();
                    resource(c.id, spec.name, spec.labels, version)
                })
                .collect(),
            Kind::Service => call(docker.list_services(None))
                .await?
                .into_iter()
                .map(|s| {
                    let version = s.version.and_then(|v| v.index);
                    let spec = s.spec.unwrap_or_default();
                    resource(s.id, spec.name, spec.labels, version)
                })
                .collect(),
        })
    }

    async fn create_network(&self, network: NetworkDefinition) -> Result<()> {
        let request = NetworkCreateRequest {
            name: network.name,
            driver: Some("overlay".into()),
            internal: Some(network.internal),
            attachable: Some(false),
            options: Some(network.options),
            labels: Some(network.labels),
            ..Default::default()
        };
        call(self.docker().await?.create_network(request)).await.map(|_| ())
    }

    async fn create_secret(&self, name: &str, data: &[u8], labels: HashMap<String, String>) -> Result<()> {
        let spec = SecretSpec { name: Some(name.into()), data: Some(STANDARD.encode(data)), labels: Some(labels), ..Default::default() };
        call(self.docker().await?.create_secret(spec)).await.map(|_| ())
    }

    async fn create_config(&self, name: &str, data: &[u8], labels: HashMap<String, String>) -> Result<()> {
        let spec = ConfigSpec { name: Some(name.into()), data: Some(STANDARD.encode(data)), labels: Some(labels), ..Default::default() };
        call(self.docker().await?.create_config(spec)).await.map(|_| ())
    }

    async fn create_service(&self, spec: serde_json::Value) -> Result<()> {
        let spec: ServiceSpec = serde_json::from_value(spec).map_err(other)?;
        call(self.docker().await?.create_service(spec, None)).await.map(|_| ())
    }

    async fn update_service(&self, id: &str, version: u64, spec: serde_json::Value) -> Result<()> {
        let spec: ServiceSpec = serde_json::from_value(spec).map_err(other)?;
        let options = UpdateServiceOptions { version: i32::try_from(version).map_err(other)?, ..Default::default() };
        call(self.docker().await?.update_service(id, spec, options, None)).await.map(|_| ())
    }

    async fn remove(&self, kind: Kind, id: &str) -> Result<()> {
        let docker = self.docker().await?;
        match kind {
            Kind::Network => call(docker.remove_network(id)).await,
            Kind::Secret => call(docker.delete_secret(id)).await,
            Kind::Config => call(docker.delete_config(id)).await,
            Kind::Service => call(docker.delete_service(id)).await,
        }
    }

    /// One container at a time, so the responses never pile up in memory.
    async fn sample_containers(&self) -> Result<ContainerSample> {
        let docker = self.docker().await?;
        let containers = call(docker.list_containers(None)).await?;
        let mut sample = ContainerSample { running: u32::try_from(containers.len()).unwrap_or(u32::MAX), ..Default::default() };
        let mut seen = HashMap::new();
        for container in containers.into_iter().take(MAX_SAMPLED_CONTAINERS) {
            let Some(id) = container.id else { continue };
            let options = StatsOptions { stream: false, one_shot: true };
            let mut stream = std::pin::pin!(docker.stats(&id, Some(options)));
            // A container may stop between the list and the stats call; skip it then.
            let Ok(Some(Ok(stats))) = tokio::time::timeout(Duration::from_secs(5), stream.next()).await else { continue };
            if let Some(memory) = &stats.memory_stats {
                let cache = memory.stats.as_ref().and_then(|s| s.get("inactive_file").copied()).unwrap_or(0);
                sample.memory_bytes += memory.usage.unwrap_or(0).saturating_sub(cache);
            }
            let Some(cpu) = &stats.cpu_stats else { continue };
            let total = cpu.cpu_usage.as_ref().and_then(|u| u.total_usage).unwrap_or(0);
            let system = cpu.system_cpu_usage.unwrap_or(0);
            if let Some((previous_total, previous_system)) = self.cpu.lock().expect("cpu counters lock").get(&id).copied() {
                let system_delta = system.saturating_sub(previous_system);
                if system_delta > 0 {
                    let share = total.saturating_sub(previous_total) as f64 / system_delta as f64;
                    sample.cpu_percent += share * f64::from(cpu.online_cpus.unwrap_or(1)) * 100.0;
                }
            }
            seen.insert(id, (total, system));
        }
        *self.cpu.lock().expect("cpu counters lock") = seen;
        Ok(sample)
    }
}
