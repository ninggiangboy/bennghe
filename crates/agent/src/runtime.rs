// SPDX-License-Identifier: AGPL-3.0-only
//! The running agent: four loops (connection, reconciler, sampler, updater) on one thread,
//! sharing the local store.
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use bn_proto::{
    IDLE_TIMEOUT_SECS, PING_INTERVAL_SECS,
    agent::{
        AgentAuth, AgentEvent, AgentHello, AppliedState, DesiredState, Heartbeat, JobResult, Metrics, NodeInfo, ObservedResource,
        ObservedState, SelfUpdate, SignedDesiredState, SupportLevel, SwarmStatus, envelope::Payload,
    },
    auth::{agent_transcript, desired_state_message},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use prost::Message;
use tokio::{
    sync::{Notify, mpsc},
    time::{Instant, MissedTickBehavior},
};

use crate::{
    config::{AgentConfig, Paths, Server},
    conn::{self, Backoff, ConnectionError, Incoming, Socket},
    dockerx::{Engine, Kind, SwarmView, api_supported},
    identity,
    localstate::{Applied, DEFAULT_OUTBOX_LIMIT, Item, Key, Store},
    metrics, reconcile, sdnotify,
    selfupdate::Updater,
};

/// Items sent and not yet acknowledged.
const WINDOW: usize = 32;
/// How many earlier epochs are remembered.
const RETIRED_EPOCHS: usize = 16;

#[derive(Debug, Clone)]
pub struct Options {
    pub version: String,
    pub protocol_major: u32,
    pub release_key: Option<String>,
    pub outbox_limit: u64,
    /// The agent takes on no new job when its disk is fuller than this.
    pub disk_refuse_percent: u64,
    pub heartbeat_every: Duration,
    pub sample_every: Duration,
    pub reconcile_every: Duration,
    /// A freshly installed release must connect and reconcile within this time.
    pub confirm_within: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            version: crate::VERSION.to_owned(),
            protocol_major: bn_proto::PROTOCOL_VERSION.major,
            release_key: crate::RELEASE_KEY.map(str::to_owned),
            outbox_limit: DEFAULT_OUTBOX_LIMIT,
            disk_refuse_percent: 95,
            heartbeat_every: Duration::from_secs(15),
            sample_every: Duration::from_secs(15),
            reconcile_every: Duration::from_secs(30),
            confirm_within: Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Shutdown,
    /// A new binary was installed; exit so the service manager starts it.
    Restart,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)).unwrap_or(0)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) async fn node_info<E: Engine>(engine: &E, paths: &crate::config::Paths) -> NodeInfo {
    let uname = rustix::system::uname();
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_owned())))
        .unwrap_or_else(|| std::env::consts::OS.to_owned());
    let docker = engine.version().await.unwrap_or_default();
    if !docker.api_version.is_empty() && !api_supported(&docker.api_version) {
        tracing::error!(api = %docker.api_version, "the Docker Engine API is older than 1.44; upgrade Docker");
    }
    // The key may not exist yet; it is created on the first connection.
    let wg_public_key = crate::wg::public_key(paths).unwrap_or_default();
    NodeInfo {
        hostname: uname.nodename().to_string_lossy().into_owned(),
        os,
        arch: std::env::consts::ARCH.to_owned(),
        kernel: uname.release().to_string_lossy().into_owned(),
        docker_version: docker.version,
        docker_api_version: docker.api_version,
        cpus: std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
        memory_bytes: metrics::memory_total(),
        wg_public_key,
    }
}

struct Shared<E> {
    paths: Paths,
    /// Where the node files go; tests replace this with a temporary directory.
    system: crate::nodeprep::SystemPaths,
    config: AgentConfig,
    key: SigningKey,
    engine: E,
    options: Options,
    store: Store,
    updater: Updater,
    tls: Arc<rustls::ClientConfig>,
    swarm: Mutex<SwarmView>,
    /// Something new is waiting to be sent.
    outbound: Notify,
    desired_changed: Notify,
    /// Counts desired states accepted from a live connection in this process.
    received: AtomicU64,
    observed: Mutex<Option<ObservedState>>,
    restart: Notify,
}

pub struct Agent<E> {
    shared: Arc<Shared<E>>,
    updates: mpsc::Receiver<SelfUpdate>,
    update_queue: mpsc::Sender<SelfUpdate>,
}

impl<E: Engine> Shared<E> {
    fn push(&self, item: Item) {
        match self.store.push(item) {
            Ok(()) => self.outbound.notify_one(),
            Err(e) => tracing::error!(error = %e, "could not write to the outbox"),
        }
    }

    fn event(&self, kind: &str, data: serde_json::Value) {
        tracing::warn!(kind, %data, "event");
        self.push(Item::Event(AgentEvent { item_id: new_id(), kind: kind.into(), at_unix_ms: now_ms(), data_json: data.to_string() }));
    }

    /// Like `event`, but the payload is never logged: it may hold a secret.
    fn quiet_event(&self, kind: &str, data: serde_json::Value) {
        tracing::info!(kind, "event");
        self.push(Item::Event(AgentEvent { item_id: new_id(), kind: kind.into(), at_unix_ms: now_ms(), data_json: data.to_string() }));
    }

    /// Records the outcome first, so a repeated request is answered even after a restart.
    fn finish_job(&self, job_id: &str, success: bool, message: &str) {
        if let Err(e) = self.store.set_job_outcome(job_id, success, message) {
            tracing::error!(error = %e, "could not record a job outcome");
        }
        self.push(Item::Result(JobResult {
            item_id: new_id(),
            job_id: job_id.into(),
            success,
            exit_code: i32::from(!success),
            message: message.into(),
            finished_at_unix_ms: now_ms(),
        }));
    }

    fn applied(&self) -> Applied {
        self.store.applied().unwrap_or_default()
    }

    fn applied_message(&self) -> AppliedState {
        let a = self.applied();
        AppliedState { cp_epoch: a.epoch, revision: a.revision, holding: a.holding }
    }

    fn heartbeat(&self) -> Heartbeat {
        let s = self.swarm.lock().expect("swarm lock").clone();
        Heartbeat {
            swarm: Some(SwarmStatus { active: s.active, node_id: s.node_id, manager: s.manager, leader: s.leader, drained: s.drained }),
            applied: Some(self.applied_message()),
        }
    }

    /// A new release has shown it works once it is connected and has applied what it was given.
    fn confirm_update(&self) {
        if self.updater.pending().is_none_or(|p| p.to != self.options.version) {
            return;
        }
        if let Some(pending) = self.updater.confirm() {
            tracing::info!(from = %pending.from, to = %pending.to, "update confirmed");
            self.finish_job(&pending.job_id, true, &format!("updated from {} to {}", pending.from, pending.to));
        }
    }

    /// Verifies a signed desired state and stores it. Older or foreign states are refused.
    fn accept(&self, cp_key: &VerifyingKey, signed: &SignedDesiredState) -> anyhow::Result<()> {
        let signature = Signature::from_slice(&signed.signature).context("malformed signature")?;
        cp_key
            .verify_strict(&desired_state_message(&signed.state), &signature)
            .context("the desired state is not signed by the control plane")?;
        let state = DesiredState::decode(signed.state.as_slice()).context("malformed desired state")?;
        if state.node_id != self.config.node_id {
            bail!("the desired state is meant for another node");
        }
        let applied = self.store.applied()?;
        if state.cp_epoch == applied.epoch && state.revision < applied.revision {
            bail!("refusing revision {} older than the applied {}", state.revision, applied.revision);
        }
        if applied.retired.contains(&state.cp_epoch) {
            bail!("refusing a state from an epoch this node has left; if a backup was restored, run `controlplane admin new-epoch`");
        }
        let new_epoch = !applied.epoch.is_empty() && state.cp_epoch != applied.epoch;
        let mut retired = applied.retired;
        if new_epoch {
            retired.push(applied.epoch.clone());
            retired.drain(..retired.len().saturating_sub(RETIRED_EPOCHS));
        }
        let holding = !state.adoption_confirmed && (applied.holding || new_epoch);
        if new_epoch && holding {
            self.event("agent.holding_for_new_epoch", serde_json::json!({ "epoch": state.cp_epoch }));
        }
        self.store.set_desired(&signed.encode_to_vec())?;
        self.store.set_applied(&Applied { epoch: state.cp_epoch, revision: state.revision, holding, retired })?;
        self.received.fetch_add(1, Ordering::SeqCst);
        self.desired_changed.notify_one();
        Ok(())
    }

    // --- Connection -----------------------------------------------------------------------

    async fn connection_loop(&self, updates: &mpsc::Sender<SelfUpdate>) {
        let mut backoff = Backoff::default();
        let mut last_error = String::new();
        loop {
            let started = Instant::now();
            let Err(error) = self.session(updates).await;
            let text = error.to_string();
            // An outage would otherwise repeat the same line every few seconds.
            if text != last_error {
                tracing::warn!(error = %text, "not connected to the control plane");
                last_error = text;
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff.reset();
                last_error.clear();
            }
            let delay = match error {
                // Asking again sooner cannot change the answer.
                ConnectionError::Rejected { code, .. } if code == "REVOKED" || code == "UNKNOWN_NODE" => Backoff::MAX,
                _ => backoff.delay(),
            };
            tokio::time::sleep(delay).await;
        }
    }

    /// One connection, from dialling until it fails.
    async fn session(&self, updates: &mpsc::Sender<SelfUpdate>) -> Result<std::convert::Infallible, ConnectionError> {
        let transport = |e: &dyn std::fmt::Display| ConnectionError::Transport(e.to_string());
        let server = Server::parse(&self.config.server).map_err(|e| transport(&e))?;
        // Asked before dialling: a slow Docker daemon must not use up the handshake timeout.
        let node = node_info(&self.engine, &self.paths).await;
        let mut socket = Socket::open(&server, self.tls.clone()).await?;
        let hello = AgentHello {
            agent_id: self.config.node_id.clone(),
            agent_version: self.options.version.clone(),
            protocol_major: self.options.protocol_major,
            protocol_minor: bn_proto::PROTOCOL_VERSION.minor,
            agent_nonce: conn::nonce().map_err(|e| transport(&e))?.to_vec(),
            server_host: server.authority.clone(),
            node: Some(node),
            applied: Some(self.applied_message()),
        };
        let verified = conn::authenticate_server(&mut socket, hello, &self.config.cp_key).await?;
        let timestamp = now_ms() / 1000;
        let message = agent_transcript(&verified.challenge.server_nonce, &self.config.node_id, &server.authority, timestamp);
        let signature = self.key.sign(&message).to_bytes().to_vec();
        socket.send(Payload::Auth(AgentAuth { timestamp_unix: timestamp, signature })).await?;
        let Payload::Welcome(welcome) = socket.expect().await? else {
            return Err(transport(&"expected a welcome"));
        };
        let full = welcome.level == SupportLevel::Full as i32;
        tracing::info!(full, "connected to the control plane");
        if !full {
            // Connected is all an outdated release can show; it is only here to be updated.
            self.confirm_update();
        }

        socket.send(Payload::Heartbeat(self.heartbeat())).await?;
        let mut in_flight: HashSet<Key> = HashSet::new();
        self.flush(&mut socket, &mut in_flight, full).await?;

        let every = |period: Duration| {
            let mut timer = tokio::time::interval_at(Instant::now() + period, period);
            timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
            timer
        };
        let mut heartbeat = every(self.options.heartbeat_every);
        let mut ping = every(Duration::from_secs(PING_INTERVAL_SECS));
        let idle = Duration::from_secs(IDLE_TIMEOUT_SECS);
        let mut deadline = Instant::now() + idle;
        loop {
            tokio::select! {
                incoming = socket.next() => {
                    deadline = Instant::now() + idle;
                    let Incoming::Message(envelope) = incoming? else { continue };
                    match envelope.payload {
                        Some(Payload::DesiredState(signed)) if full => {
                            if let Err(e) = self.accept(&verified.cp_key, &signed) {
                                self.event("agent.desired_state_refused", serde_json::json!({ "reason": e.to_string() }));
                            }
                        }
                        Some(Payload::Ack(ack)) => {
                            for key in self.store.ack(&ack.item_ids).map_err(|e| transport(&e))? {
                                in_flight.remove(&key);
                            }
                            self.flush(&mut socket, &mut in_flight, full).await?;
                        }
                        Some(Payload::SelfUpdate(update)) => {
                            // A full queue means an update is already being handled.
                            let _ = updates.try_send(update);
                        }
                        Some(Payload::Reject(r)) => return Err(ConnectionError::Rejected { code: r.code, message: r.message }),
                        _ => {}
                    }
                }
                _ = heartbeat.tick() => socket.send(Payload::Heartbeat(self.heartbeat())).await?,
                _ = ping.tick() => socket.ping().await?,
                _ = self.outbound.notified() => self.flush(&mut socket, &mut in_flight, full).await?,
                _ = tokio::time::sleep_until(deadline) => return Err(transport(&"the control plane stopped answering")),
            }
        }
    }

    async fn flush(&self, socket: &mut Socket, in_flight: &mut HashSet<Key>, full: bool) -> Result<(), ConnectionError> {
        if full {
            let observed = self.observed.lock().expect("observed lock").take();
            if let Some(observed) = observed {
                socket.send(Payload::ObservedState(observed)).await?;
            }
        }
        let room = WINDOW.saturating_sub(in_flight.len());
        let batch = self
            .store
            // The frozen channel carries job results only.
            .next_batch(in_flight, room, |p| full || matches!(p, Payload::JobResult(_)))
            .map_err(|e| ConnectionError::Transport(e.to_string()))?;
        for (key, payload) in batch {
            socket.send(payload).await?;
            in_flight.insert(key);
        }
        Ok(())
    }

    // --- Reconciler -----------------------------------------------------------------------

    async fn reconcile_loop(&self) {
        let mut handled = 0;
        let mut last_errors: Vec<String> = Vec::new();
        // The first tick is immediate, so the stored state is re-applied at start-up even when
        // the control plane is unreachable.
        let mut tick = tokio::time::interval(self.options.reconcile_every);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.desired_changed.notified() => {}
                _ = tick.tick() => {}
            }
            let received = self.received.load(Ordering::SeqCst);
            let Some(state) = self
                .store
                .desired()
                .ok()
                .flatten()
                .and_then(|b| SignedDesiredState::decode(b.as_slice()).ok())
                .and_then(|s| DesiredState::decode(s.state.as_slice()).ok())
            else {
                continue;
            };
            let deletions = !self.applied().holding;
            let spec = state.node.clone().unwrap_or_default();

            // Networking first: files Docker needs, the interface, the firewall, Swarm membership.
            let network = reconcile::apply_network(&self.paths, &self.system, &self.engine, &spec).await;
            let mut errors = network.report.errors.clone();

            let node = reconcile::apply_node(&self.paths.managed_files(), &spec, deletions);
            // A release proves itself by connecting and applying its files. Networking that needs
            // root may fail without the agent being broken, so it is reported, not fatal.
            let node_ok = node.errors.is_empty();
            errors.extend(node.errors);

            if let Some(cluster) = &state.cluster {
                match self.engine.swarm().await {
                    // Cluster resources have exactly one writer: the agent on the leader.
                    Ok(swarm) if swarm.leader => {
                        let report = reconcile::apply_cluster(&self.engine, cluster, deletions).await;
                        errors.extend(report.errors);
                        self.lead(cluster, &network).await;
                    }
                    Ok(_) => {}
                    Err(e) => errors.push(format!("reading the Swarm state: {e}")),
                }
            }
            if errors != last_errors {
                if !errors.is_empty() {
                    self.event("reconcile.failed", serde_json::json!({ "errors": errors }));
                }
                last_errors.clone_from(&errors);
            }
            // Report once per state received over this process's connections.
            if received > handled {
                handled = received;
                let observed = self.observe(errors, &network).await;
                *self.observed.lock().expect("observed lock") = Some(observed);
                self.outbound.notify_one();
                if node_ok {
                    self.confirm_update();
                }
            }
        }
    }

    /// The leader's extra duties: hand the join tokens to the control plane, put the readiness
    /// labels on nodes and forget nodes that have left.
    async fn lead(&self, cluster: &bn_proto::agent::ClusterSpec, network: &reconcile::NetworkOutcome) {
        if let Ok(tokens) = self.engine.join_tokens().await {
            // An event rather than a new payload type: it already has an id, so the control plane
            // acknowledges it and the outbox keeps it across an outage. It is never logged,
            // because the tokens are secrets.
            self.quiet_event(
                "swarm.join_tokens",
                serde_json::json!({
                    "swarm_id": tokens.swarm_id,
                    "worker": tokens.worker,
                    "manager": tokens.manager,
                    "manager_addr": network.wireguard.address,
                }),
            );
        }
        for labels in &cluster.node_labels {
            if let Err(e) = self.engine.set_node_labels(&labels.node_id, labels.labels.clone()).await {
                tracing::warn!(node = %labels.node_id, error = %e, "could not set Swarm node labels");
            }
        }
        for node in &cluster.forget_node_ids {
            if let Err(e) = self.engine.forget_swarm_node(node).await {
                tracing::warn!(node = %node, error = %e, "could not forget a Swarm node");
            }
        }
    }

    async fn observe(&self, errors: Vec<String>, network: &reconcile::NetworkOutcome) -> ObservedState {
        let swarm = self.engine.swarm().await.unwrap_or_default();
        let mut observed = ObservedState {
            applied: Some(self.applied_message()),
            files: reconcile::list_files(&self.paths.managed_files()),
            errors,
            ready: network.not_ready.is_empty(),
            not_ready: network.not_ready.clone(),
            wireguard: Some(network.wireguard.clone().into_proto()),
            swarm: Some(SwarmStatus {
                active: swarm.active,
                node_id: swarm.node_id.clone(),
                manager: swarm.manager,
                leader: swarm.leader,
                drained: swarm.drained,
            }),
            firewall_backend: network.firewall_backend.clone().unwrap_or_default(),
            ..Default::default()
        };
        if !swarm.manager {
            return observed;
        }
        for kind in [Kind::Network, Kind::Secret, Kind::Config, Kind::Service] {
            let Ok(list) = self.engine.list(kind).await else { continue };
            let list: Vec<ObservedResource> =
                list.into_iter().map(|r| ObservedResource { name: r.name, id: r.id, managed: r.managed, version: r.version }).collect();
            match kind {
                Kind::Network => observed.networks = list,
                Kind::Secret => observed.secrets = list,
                Kind::Config => observed.configs = list,
                Kind::Service => observed.services = list,
            }
        }
        observed
    }

    // --- Sampler --------------------------------------------------------------------------

    async fn sample_loop(&self) {
        let mut sampler = metrics::Sampler::default();
        let mut tick = tokio::time::interval(self.options.sample_every);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Ok(swarm) = self.engine.swarm().await {
                *self.swarm.lock().expect("swarm lock") = swarm;
            }
            let host = sampler.sample(&self.paths.data);
            let containers = self.engine.sample_containers().await.unwrap_or_default();
            self.push(Item::Metrics(Metrics {
                item_id: new_id(),
                at_unix_ms: now_ms(),
                cpu_percent: host.cpu_percent,
                memory_used_bytes: host.memory_used_bytes,
                memory_total_bytes: host.memory_total_bytes,
                disk_used_bytes: host.disk_used_bytes,
                disk_total_bytes: host.disk_total_bytes,
                load1: host.load1,
                agent_rss_bytes: host.agent_rss_bytes,
                containers_running: containers.running,
                containers_cpu_percent: containers.cpu_percent,
                containers_memory_bytes: containers.memory_bytes,
            }));
        }
    }

    // --- Updater --------------------------------------------------------------------------

    /// Reports an update that was rolled back before this start.
    fn report_failed_update(&self) {
        if let Some(failed) = self.updater.take_failed() {
            let message = format!("{} did not come up; kept {}", failed.to, self.options.version);
            self.event("agent.update_rolled_back", serde_json::json!({ "from": failed.from, "to": failed.to }));
            self.finish_job(&failed.job_id, false, &message);
        }
    }

    async fn update(&self, update: SelfUpdate) {
        // While a new release is proving itself, repeats of its job are expected.
        if self.updater.pending().is_some() {
            return;
        }
        if let Ok(Some((success, message))) = self.store.job_outcome(&update.job_id) {
            self.finish_job(&update.job_id, success, &message);
            return;
        }
        if update.version == self.options.version {
            self.finish_job(&update.job_id, true, "already running this release");
            return;
        }
        let (used, total) = metrics::disk(&self.paths.data);
        if total > 0 && used.saturating_mul(100) / total > self.options.disk_refuse_percent {
            self.event("job.refused_disk_full", serde_json::json!({ "job_id": update.job_id }));
            let message = format!("the disk is more than {}% full", self.options.disk_refuse_percent);
            self.finish_job(&update.job_id, false, &message);
            return;
        }
        tracing::info!(version = %update.version, "downloading a new release");
        let installed = match self.updater.fetch(&update.base_url, &update.version, &self.tls).await {
            Ok(()) => self.updater.install(&update.job_id, &update.version),
            Err(e) => Err(e),
        };
        match installed {
            Ok(()) => {
                tracing::info!(version = %update.version, "installed; restarting");
                self.restart.notify_one();
            }
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "update failed");
                self.finish_job(&update.job_id, false, &format!("{e:#}"));
            }
        }
    }

    /// Fails the process when a new release does not confirm itself in time; `preflight.sh` then
    /// restores the previous one.
    async fn confirm_deadline(&self) {
        if self.updater.pending().is_none() {
            return std::future::pending().await;
        }
        tokio::time::sleep(self.options.confirm_within).await;
        if self.updater.pending().is_none() {
            std::future::pending::<()>().await;
        }
    }
}

impl<E: Engine> Agent<E> {
    /// Opens the state of an enrolled node.
    pub fn open(paths: Paths, engine: E, options: Options) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        let system = crate::nodeprep::SystemPaths::default();
        // Only a Linux node has the system files to place; elsewhere (a developer machine running
        // the tests) they stay inside the agent's own directory.
        #[cfg(not(target_os = "linux"))]
        let system = crate::nodeprep::SystemPaths::under(&paths.data);
        Self::open_with(paths, system, engine, options)
    }

    /// `open` with explicit system paths, so unit tests never touch `/etc` or `/var`.
    pub fn open_with(paths: Paths, system: crate::nodeprep::SystemPaths, engine: E, options: Options) -> anyhow::Result<Self> {
        let config = AgentConfig::load(&paths)?;
        let key = identity::load(&paths)?;
        let store = Store::open(&paths.state(), options.outbox_limit).context("opening state.db")?;
        let updater = Updater::new(paths.clone(), options.release_key.clone(), &options.version)?;
        let tls = conn::tls::client_config(config.ca_file.as_deref())?;
        let (update_queue, updates) = mpsc::channel(1);
        let shared = Arc::new(Shared {
            paths,
            system,
            config,
            key,
            engine,
            options,
            store,
            updater,
            tls,
            swarm: Mutex::default(),
            outbound: Notify::new(),
            desired_changed: Notify::new(),
            received: AtomicU64::new(0),
            observed: Mutex::default(),
            restart: Notify::new(),
        });
        Ok(Self { shared, updates, update_queue })
    }

    #[cfg(feature = "testing")]
    pub fn store(&self) -> StoreHandle<E> {
        StoreHandle(self.shared.clone())
    }

    /// Runs until `shutdown` resolves or a new release has been installed. An error means the
    /// freshly installed release never confirmed itself.
    pub async fn run(self, shutdown: impl std::future::Future<Output = ()>) -> anyhow::Result<Exit> {
        let Self { shared, mut updates, update_queue } = self;
        shared.report_failed_update();
        sdnotify::ready();
        let updater = async {
            while let Some(update) = updates.recv().await {
                shared.update(update).await;
            }
        };
        // Everything shares one task, so nothing here may block the thread for long.
        tokio::select! {
            _ = shared.connection_loop(&update_queue) => bail!("the connection loop ended"),
            _ = shared.reconcile_loop() => bail!("the reconcile loop ended"),
            _ = shared.sample_loop() => bail!("the metrics loop ended"),
            _ = updater => bail!("the update loop ended"),
            _ = sdnotify::watchdog() => bail!("the watchdog loop ended"),
            _ = shared.confirm_deadline() => bail!("the new release did not confirm itself in time"),
            _ = shared.restart.notified() => Ok(Exit::Restart),
            _ = shutdown => Ok(Exit::Shutdown),
        }
    }
}

/// Lets a test look at the store of an agent that is running.
#[cfg(feature = "testing")]
pub struct StoreHandle<E>(Arc<Shared<E>>);

#[cfg(feature = "testing")]
impl<E> std::ops::Deref for StoreHandle<E> {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.0.store
    }
}

#[cfg(test)]
mod tests {
    use bn_proto::agent::NodeSpec;
    use ed25519_dalek::Signer;

    use super::*;
    use crate::testing::{FakeEngine, tempdir};

    fn agent() -> Agent<FakeEngine> {
        agent_with(Options { version: "1.0.0".into(), ..Options::default() })
    }

    fn agent_with(options: Options) -> Agent<FakeEngine> {
        let paths = Paths::new(tempdir());
        let config = AgentConfig {
            server: "http://127.0.0.1:1".into(),
            cp_key: format!("sha256:{}", "0".repeat(64)),
            node_id: "node-1".into(),
            cluster_id: "c".into(),
            ca_file: None,
        };
        config.save(&paths).unwrap();
        identity::load_or_create(&paths).unwrap();
        Agent::open(paths, FakeEngine::default(), options).unwrap()
    }

    fn cp() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn signed(key: &SigningKey, node: &str, epoch: &str, revision: u64, confirmed: bool) -> SignedDesiredState {
        let state = DesiredState {
            node_id: node.into(),
            cluster_id: "c".into(),
            cp_epoch: epoch.into(),
            revision,
            adoption_confirmed: confirmed,
            node: Some(NodeSpec::default()),
            cluster: None,
        }
        .encode_to_vec();
        let signature = key.sign(&desired_state_message(&state)).to_bytes().to_vec();
        SignedDesiredState { state, signature }
    }

    #[test]
    fn only_signed_states_for_this_node_are_accepted() {
        let agent = agent();
        let (s, key) = (&agent.shared, cp().verifying_key());
        assert!(s.accept(&key, &signed(&SigningKey::from_bytes(&[1; 32]), "node-1", "e1", 1, true)).is_err(), "wrong signer");
        let mut tampered = signed(&cp(), "node-1", "e1", 1, true);
        *tampered.state.last_mut().unwrap() ^= 1;
        assert!(s.accept(&key, &tampered).is_err(), "tampered");
        assert!(s.accept(&key, &signed(&cp(), "node-2", "e1", 1, true)).is_err(), "another node's state");
        assert_eq!(s.applied(), Applied::default(), "nothing was stored");
        s.accept(&key, &signed(&cp(), "node-1", "e1", 1, true)).unwrap();
        assert_eq!(s.applied(), Applied { epoch: "e1".into(), revision: 1, holding: false, retired: vec![] });
    }

    #[test]
    fn older_revisions_of_the_same_epoch_are_refused() {
        let agent = agent();
        let (s, key) = (&agent.shared, cp().verifying_key());
        s.accept(&key, &signed(&cp(), "node-1", "e1", 5, true)).unwrap();
        assert!(s.accept(&key, &signed(&cp(), "node-1", "e1", 4, true)).is_err());
        s.accept(&key, &signed(&cp(), "node-1", "e1", 5, true)).unwrap();
        assert_eq!(s.applied().revision, 5);
    }

    #[test]
    fn a_new_epoch_holds_deletions_until_an_admin_confirms() {
        let agent = agent();
        let (s, key) = (&agent.shared, cp().verifying_key());
        s.accept(&key, &signed(&cp(), "node-1", "e1", 9, false)).unwrap();
        assert!(!s.applied().holding, "the first epoch a node sees is not a restore");

        // The restored control plane starts from a lower revision.
        s.accept(&key, &signed(&cp(), "node-1", "e2", 2, false)).unwrap();
        assert_eq!(s.applied(), Applied { epoch: "e2".into(), revision: 2, holding: true, retired: vec!["e1".into()] });
        s.accept(&key, &signed(&cp(), "node-1", "e2", 3, false)).unwrap();
        assert!(s.applied().holding, "holding lasts until it is confirmed");
        s.accept(&key, &signed(&cp(), "node-1", "e2", 4, true)).unwrap();
        assert!(!s.applied().holding);

        // A captured state from before the restore cannot be replayed to bring deletions back.
        assert!(s.accept(&key, &signed(&cp(), "node-1", "e1", 99, true)).is_err());
        assert_eq!(s.applied().epoch, "e2");
    }

    #[tokio::test]
    async fn a_full_disk_refuses_the_job_and_records_why() {
        // Any real filesystem is more than 0% full.
        let agent = agent_with(Options { version: "1.0.0".into(), disk_refuse_percent: 0, ..Options::default() });
        let s = &agent.shared;
        s.update(SelfUpdate { job_id: "j".into(), version: "2.0.0".into(), base_url: "http://127.0.0.1:1".into() }).await;
        let (success, message) = s.store.job_outcome("j").unwrap().unwrap();
        assert!(!success && message.contains("full"), "{message}");
        let queued = s.store.next_batch(&HashSet::new(), 10, |_| true).unwrap();
        assert!(queued.iter().any(|(_, p)| matches!(p, Payload::Event(e) if e.kind == "job.refused_disk_full")));
    }

    #[tokio::test]
    async fn repeated_and_same_version_updates_are_answered_without_downloading() {
        let agent = agent();
        let s = &agent.shared;
        s.update(SelfUpdate { job_id: "j".into(), version: "1.0.0".into(), base_url: "http://127.0.0.1:1".into() }).await;
        assert_eq!(s.store.job_outcome("j").unwrap(), Some((true, "already running this release".into())));
        s.store.set_job_outcome("k", false, "earlier failure").unwrap();
        s.update(SelfUpdate { job_id: "k".into(), version: "2.0.0".into(), base_url: "http://127.0.0.1:1".into() }).await;
        let results = s.store.next_batch(&HashSet::new(), 10, |p| matches!(p, Payload::JobResult(_))).unwrap();
        assert_eq!(results.len(), 2);
    }
}
