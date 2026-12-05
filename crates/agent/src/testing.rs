// SPDX-License-Identifier: AGPL-3.0-only
//! Test support, also used by the control plane's integration tests: an in-memory Docker Engine.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use crate::dockerx::{
    ContainerSample, Engine, EngineError, EngineVersion, HASH_LABEL, JoinTokens, Kind, MANAGED_LABEL, NetworkDefinition, Resource, Result,
    SwarmNode, SwarmView,
};

pub fn tempdir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bn-agent-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create a temporary directory");
    dir
}

#[derive(Default)]
struct State {
    swarm: SwarmView,
    resources: Vec<(Kind, Resource, serde_json::Value)>,
    next_id: u64,
    update_calls: usize,
    conflict_next: bool,
    init: Option<(String, String)>,
    join: Option<(Vec<String>, String)>,
    nodes: Vec<SwarmNode>,
    labels: std::collections::HashMap<String, std::collections::HashMap<String, String>>,
    forgotten: Vec<String>,
    ingress_mtu: Option<String>,
}

#[derive(Clone, Default)]
pub struct FakeEngine {
    state: Arc<Mutex<State>>,
}

impl FakeEngine {
    pub fn leader() -> Self {
        let engine = Self::default();
        engine.state.lock().expect("lock").swarm =
            SwarmView { active: true, node_id: "swarm-node".into(), manager: true, leader: true, drained: false };
        engine
    }

    /// Sets the Swarm nodes this engine reports, for drain-progress and removal tests.
    pub fn set_swarm_nodes(&self, nodes: Vec<SwarmNode>) {
        self.state.lock().expect("lock").nodes = nodes;
    }

    pub fn init_args(&self) -> Option<(String, String)> {
        self.state.lock().expect("lock").init.clone()
    }

    pub fn join_args(&self) -> Option<(Vec<String>, String)> {
        self.state.lock().expect("lock").join.clone()
    }

    pub fn forgotten(&self) -> Vec<String> {
        self.state.lock().expect("lock").forgotten.clone()
    }

    pub fn labels(&self, node_id: &str) -> std::collections::HashMap<String, String> {
        self.state.lock().expect("lock").labels.get(node_id).cloned().unwrap_or_default()
    }

    fn insert(&self, kind: Kind, name: &str, labels: &std::collections::HashMap<String, String>, spec: serde_json::Value) {
        let mut state = self.state.lock().expect("lock");
        state.next_id += 1;
        let resource = Resource {
            id: format!("id{}", state.next_id),
            name: name.into(),
            managed: labels.get(MANAGED_LABEL).is_some_and(|v| v == "true"),
            hash: labels.get(HASH_LABEL).cloned(),
            version: 1,
        };
        state.resources.push((kind, resource, spec));
    }

    pub fn add_foreign(&self, kind: Kind, name: &str) {
        self.insert(kind, name, &Default::default(), serde_json::Value::Null);
    }

    pub fn names(&self, kind: Kind) -> Vec<String> {
        let state = self.state.lock().expect("lock");
        let mut names: Vec<String> = state.resources.iter().filter(|(k, ..)| *k == kind).map(|(_, r, _)| r.name.clone()).collect();
        names.sort();
        names
    }

    pub fn service_image(&self, name: &str) -> Option<String> {
        let state = self.state.lock().expect("lock");
        let (.., spec) = state.resources.iter().find(|(k, r, _)| *k == Kind::Service && r.name == name)?;
        spec["TaskTemplate"]["ContainerSpec"]["Image"].as_str().map(str::to_owned)
    }

    pub fn conflict_next_update(&self) {
        self.state.lock().expect("lock").conflict_next = true;
    }

    pub fn update_calls(&self) -> usize {
        self.state.lock().expect("lock").update_calls
    }
}

fn service_labels(spec: &serde_json::Value) -> std::collections::HashMap<String, String> {
    spec["Labels"]
        .as_object()
        .map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect())
        .unwrap_or_default()
}

impl Engine for FakeEngine {
    async fn version(&self) -> Result<EngineVersion> {
        Ok(EngineVersion { version: "29.0.0".into(), api_version: "1.52".into() })
    }
    async fn swarm(&self) -> Result<SwarmView> {
        Ok(self.state.lock().expect("lock").swarm.clone())
    }
    async fn list(&self, kind: Kind) -> Result<Vec<Resource>> {
        let state = self.state.lock().expect("lock");
        Ok(state.resources.iter().filter(|(k, ..)| *k == kind).map(|(_, r, _)| r.clone()).collect())
    }
    async fn create_network(&self, network: NetworkDefinition) -> Result<()> {
        self.insert(Kind::Network, &network.name, &network.labels, serde_json::Value::Null);
        Ok(())
    }
    async fn create_secret(&self, name: &str, _data: &[u8], labels: std::collections::HashMap<String, String>) -> Result<()> {
        self.insert(Kind::Secret, name, &labels, serde_json::Value::Null);
        Ok(())
    }
    async fn create_config(&self, name: &str, _data: &[u8], labels: std::collections::HashMap<String, String>) -> Result<()> {
        self.insert(Kind::Config, name, &labels, serde_json::Value::Null);
        Ok(())
    }
    async fn create_service(&self, spec: serde_json::Value) -> Result<()> {
        let name = spec["Name"].as_str().unwrap_or_default().to_owned();
        self.insert(Kind::Service, &name, &service_labels(&spec), spec);
        Ok(())
    }
    async fn update_service(&self, id: &str, version: u64, spec: serde_json::Value) -> Result<()> {
        let mut state = self.state.lock().expect("lock");
        state.update_calls += 1;
        let conflict = std::mem::take(&mut state.conflict_next);
        let entry = state.resources.iter_mut().find(|(_, r, _)| r.id == id).ok_or_else(|| EngineError::Other("gone".into()))?;
        if conflict || entry.1.version != version {
            return Err(EngineError::VersionConflict);
        }
        entry.1.version += 1;
        entry.1.hash = service_labels(&spec).get(HASH_LABEL).cloned();
        entry.2 = spec;
        Ok(())
    }
    async fn remove(&self, kind: Kind, id: &str) -> Result<()> {
        self.state.lock().expect("lock").resources.retain(|(k, r, _)| !(*k == kind && r.id == id));
        Ok(())
    }
    async fn sample_containers(&self) -> Result<ContainerSample> {
        Ok(ContainerSample { running: 2, cpu_percent: 1.5, memory_bytes: 1024 })
    }

    // --- Swarm membership -----------------------------------------------------------------

    async fn init_swarm(&self, listen: &str, address: &str, _overlay_mtu: Option<u32>) -> Result<()> {
        let mut state = self.state.lock().expect("lock");
        state.init = Some((listen.into(), address.into()));
        state.swarm = SwarmView { active: true, node_id: "fake-swarm-node".into(), manager: true, leader: true, drained: false };
        Ok(())
    }

    async fn join_swarm(&self, _listen: &str, _address: &str, managers: &[String], token: &str) -> Result<()> {
        let mut state = self.state.lock().expect("lock");
        state.join = Some((managers.to_vec(), token.into()));
        state.swarm = SwarmView { active: true, node_id: "fake-swarm-node".into(), manager: false, leader: false, drained: false };
        Ok(())
    }

    async fn leave_swarm(&self) -> Result<()> {
        self.state.lock().expect("lock").swarm = SwarmView::default();
        Ok(())
    }

    async fn set_node_role(&self, _node_id: &str, role: &str) -> Result<()> {
        self.state.lock().expect("lock").swarm.manager = role == "manager";
        Ok(())
    }

    async fn set_node_availability(&self, _node_id: &str, availability: &str) -> Result<()> {
        self.state.lock().expect("lock").swarm.drained = availability == "drain";
        Ok(())
    }

    async fn set_node_labels(&self, node_id: &str, labels: std::collections::HashMap<String, String>) -> Result<()> {
        self.state.lock().expect("lock").labels.insert(node_id.into(), labels);
        Ok(())
    }

    async fn swarm_nodes(&self) -> Result<Vec<SwarmNode>> {
        Ok(self.state.lock().expect("lock").nodes.clone())
    }

    async fn join_tokens(&self) -> Result<JoinTokens> {
        Ok(JoinTokens { swarm_id: "fake-swarm".into(), worker: "SWMTKN-worker".into(), manager: "SWMTKN-manager".into() })
    }

    async fn forget_swarm_node(&self, node_id: &str) -> Result<()> {
        self.state.lock().expect("lock").forgotten.push(node_id.into());
        Ok(())
    }

    async fn firewall_backend(&self) -> Result<Option<String>> {
        Ok(Some("iptables".into()))
    }

    async fn ingress_mtu(&self) -> Result<Option<String>> {
        Ok(self.state.lock().expect("lock").ingress_mtu.clone())
    }

    async fn recreate_ingress(&self, mtu: u32) -> Result<()> {
        self.state.lock().expect("lock").ingress_mtu = Some(mtu.to_string());
        Ok(())
    }
}

/// A release server on a local port with its own signing key, laid out like GitHub Releases.
mod releases {
    use std::{
        collections::HashMap,
        io::Cursor,
        sync::{Arc, Mutex},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    pub struct FakeReleases {
        base_url: String,
        keys: minisign::KeyPair,
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    }

    impl FakeReleases {
        pub async fn start() -> Self {
            let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let base_url = format!("http://{}", listener.local_addr().expect("address"));
            let served = files.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let served = served.clone();
                    tokio::spawn(async move {
                        let mut request = vec![0; 4096];
                        let read = stream.read(&mut request).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&request[..read]);
                        let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        let body = served.lock().expect("lock").get(&path).cloned();
                        let (status, body) = match body {
                            Some(body) => ("200 OK", body),
                            None => ("404 Not Found", Vec::new()),
                        };
                        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            let keys = minisign::KeyPair::generate_unencrypted_keypair().expect("keys");
            Self { base_url, keys, files }
        }

        pub fn base_url(&self) -> String {
            self.base_url.clone()
        }

        pub fn public_key(&self) -> String {
            self.keys.pk.to_base64()
        }

        fn path(version: &str) -> String {
            format!("/v{version}/{}", crate::selfupdate::artifact_name())
        }

        /// Publishes a release whose signature carries `comment`.
        pub fn publish(&self, version: &str, binary: &[u8], comment: &str) {
            let signature = minisign::sign(None, &self.keys.sk, Cursor::new(binary), Some(comment), None).expect("sign");
            let mut files = self.files.lock().expect("lock");
            files.insert(Self::path(version), binary.to_vec());
            files.insert(format!("{}.minisig", Self::path(version)), signature.into_string().into_bytes());
        }

        /// Replaces the binary of a published release without re-signing it.
        pub fn tamper(&self, version: &str, binary: &[u8]) {
            self.files.lock().expect("lock").insert(Self::path(version), binary.to_vec());
        }
    }
}

pub use releases::FakeReleases;
