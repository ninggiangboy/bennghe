// SPDX-License-Identifier: AGPL-3.0-only
//! The control plane and real agents talking over a local socket: enrolment, authentication in
//! both directions, authorisation, outages, restores and self-update.
mod common;

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use axum::http::StatusCode;
use bn_agent::{
    Agent, Exit, Options, StoreHandle,
    config::{AgentConfig, Paths, Server},
    conn::{self, ConnectionError, Socket},
    identity,
    localstate::Item,
    testing::{FakeEngine, FakeReleases, tempdir},
};
use bn_cp::{
    agentgw::Gateway,
    app::{self, AppState},
    cluster::{self, rollout},
    config::Config,
    jobs,
    node::monitor,
    secrets::{Identity, Secrets, SigningKeyFile},
};
use bn_proto::{
    agent::{
        AgentAuth, AgentEvent, AgentHello, Heartbeat, JobResult, Metrics, SupportLevel, SwarmJoinTokens, SwarmStatus, envelope::Payload,
    },
    auth::{agent_transcript, fingerprint},
};
use common::*;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use uuid::Uuid;

// --- Harness -------------------------------------------------------------------------------

/// A control plane listening on a real port, which can be stopped and started again.
struct Cp {
    pool: PgPool,
    dir: std::path::PathBuf,
    addr: SocketAddr,
    app: App,
    state: AppState,
    server: JoinHandle<()>,
    protocol: u32,
}

#[derive(Default)]
struct Setup {
    protocol: Option<u32>,
    release_base: Option<String>,
    agent_version: Option<String>,
}

async fn serve(
    pool: &PgPool,
    dir: &std::path::Path,
    addr: SocketAddr,
    setup: &Setup,
    protocol: u32,
) -> (App, AppState, SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secrets = Secrets::load(&dir.join("master.key")).unwrap();
    secrets.verify_against(pool).await.unwrap();
    let identity = Identity::ensure(pool, &dir.join("signing.key")).await.unwrap();
    jobs::init(pool).await.unwrap();
    let mut config = Config::for_tests(dir.to_path_buf());
    config.public_domain = Some(addr.to_string());
    if let Some(base) = &setup.release_base {
        config.agent_release_base.clone_from(base);
    }
    if let Some(version) = &setup.agent_version {
        config.agent_version.clone_from(version);
    }
    let built =
        app::build_with_gateway(pool.clone(), Arc::new(secrets), Arc::new(config), Arc::new(identity), Gateway::new(protocol)).unwrap();
    let service = built.router.clone().into_make_service_with_connect_info::<SocketAddr>();
    let server = tokio::spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    (App { router: built.router, pool: pool.clone(), state: built.state.clone() }, built.state, addr, server)
}

impl Cp {
    async fn start(pool: PgPool) -> Self {
        Self::start_with(pool, Setup::default()).await
    }

    async fn start_with(pool: PgPool, setup: Setup) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempdir();
        Secrets::generate_file(&dir.join("master.key")).unwrap();
        SigningKeyFile::generate(&dir.join("signing.key")).unwrap();
        let protocol = setup.protocol.unwrap_or(1);
        let (app, state, addr, server) = serve(&pool, &dir, "127.0.0.1:0".parse().unwrap(), &setup, protocol).await;
        Self { pool, dir, addr, app, state, server, protocol }
    }

    fn stop(&self) {
        self.server.abort();
        self.state.gateway.sessions.disconnect_all();
    }

    async fn restart(&mut self) {
        self.stop();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (app, state, _, server) = serve(&self.pool, &self.dir, self.addr, &Setup::default(), self.protocol).await;
        (self.app, self.state, self.server) = (app, state, server);
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn fingerprint(&self) -> String {
        fingerprint(self.state.identity.signing_key.verifying_key().as_bytes())
    }

    async fn owner(&self) -> Client {
        signed_in(&self.app, &format!("{}@example.com", Uuid::new_v4()), Some("owner")).await.0
    }

    async fn cluster(&self, owner: &mut Client, name: &str) -> Uuid {
        let r = owner.post("/api/v1/clusters", json!({ "name": name })).await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["id"].as_str().unwrap().parse().unwrap()
    }

    async fn token(&self, owner: &mut Client, cluster: Uuid) -> String {
        let r = owner.post(&format!("/api/v1/clusters/{cluster}/join-tokens"), json!({})).await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["token"].as_str().unwrap().to_owned()
    }

    /// Enrols a new node and returns where its files are.
    async fn enroll(&self, owner: &mut Client, cluster: Uuid) -> (Paths, AgentConfig) {
        let token = self.token(owner, cluster).await;
        let paths = Paths::new(tempdir());
        let config =
            bn_agent::enroll(&paths, &FakeEngine::default(), &options(), &self.url(), &self.fingerprint(), &token, None).await.unwrap();
        (paths, config)
    }
}

fn options() -> Options {
    Options {
        version: "1.0.0".into(),
        heartbeat_every: Duration::from_millis(100),
        sample_every: Duration::from_millis(100),
        reconcile_every: Duration::from_millis(100),
        // The tests must not depend on how full the developer's disk is; refusal has its own test.
        disk_refuse_percent: 100,
        ..Options::default()
    }
}

struct Running {
    store: StoreHandle<FakeEngine>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<Exit>>,
}

fn run(agent: Agent<FakeEngine>) -> Running {
    let store = agent.store();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(agent.run(async move {
        let _ = stopped.await;
    }));
    Running { store, stop, task }
}

fn start_agent(paths: &Paths, options: Options) -> Running {
    run(Agent::open(paths.clone(), FakeEngine::default(), options).unwrap())
}

impl Running {
    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..600 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting until {what}");
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn node_text(pool: &PgPool, id: &str, column: &'static str) -> String {
    let sql = format!("select coalesce({column}::text, '') from nodes where id = $1::uuid");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(id).fetch_one(pool).await.unwrap()
}

/// A hand-driven agent, to send what a well-behaved one never would.
struct Raw {
    socket: Socket,
}

struct NodeKey {
    key: SigningKey,
    node_id: String,
}

fn key_of(paths: &Paths) -> NodeKey {
    NodeKey { key: identity::load(paths).unwrap(), node_id: AgentConfig::load(paths).unwrap().node_id }
}

fn hello(cp: &Cp, node_id: &str, protocol: u32) -> AgentHello {
    AgentHello {
        agent_id: node_id.into(),
        agent_version: "1.0.0".into(),
        protocol_major: protocol,
        agent_nonce: conn::nonce().unwrap().to_vec(),
        server_host: cp.addr.to_string(),
        node: Some(Default::default()),
        ..Default::default()
    }
}

async fn dial(cp: &Cp) -> Socket {
    let server = Server::parse(&cp.url()).unwrap();
    Socket::open(&server, conn::tls::client_config(None).unwrap()).await.unwrap()
}

/// Runs the handshake with a chosen timestamp and signing key; returns what the server answered.
async fn handshake(cp: &Cp, who: &NodeKey, protocol: u32, clock_offset: i64) -> (Socket, Result<Payload, ConnectionError>, Vec<u8>) {
    let mut socket = dial(cp).await;
    let verified = conn::authenticate_server(&mut socket, hello(cp, &who.node_id, protocol), &cp.fingerprint()).await.unwrap();
    let timestamp = chrono::Utc::now().timestamp() + clock_offset;
    let message = agent_transcript(&verified.challenge.server_nonce, &who.node_id, &cp.addr.to_string(), timestamp);
    let signature = who.key.sign(&message).to_bytes().to_vec();
    socket.send(Payload::Auth(AgentAuth { timestamp_unix: timestamp, signature: signature.clone() })).await.unwrap();
    let answer = socket.expect().await;
    (socket, answer, signature)
}

impl Raw {
    async fn connect(cp: &Cp, paths: &Paths) -> Self {
        let (socket, answer, _) = handshake(cp, &key_of(paths), 1, 0).await;
        assert!(matches!(answer, Ok(Payload::Welcome(_))), "{answer:?}");
        Self { socket }
    }

    async fn send(&mut self, payload: Payload) {
        self.socket.send(payload).await.unwrap();
    }

    /// The next message that `pick` accepts.
    async fn receive<T>(&mut self, pick: impl Fn(Payload) -> Option<T>) -> Option<T> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(payload) = self.socket.expect().await
                    && let Some(found) = pick(payload)
                {
                    return found;
                }
            }
        })
        .await
        .ok()
    }
}

fn rejection(answer: Result<Payload, ConnectionError>) -> String {
    match answer {
        Err(ConnectionError::Rejected { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// --- Enrolment and handshake ---------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_node_enrols_connects_and_receives_signed_state(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;

    let r = owner.post(&format!("/api/v1/clusters/{cluster}/join-tokens"), json!({})).await;
    let command = r.body["command"].as_str().unwrap();
    assert!(command.contains("install-agent.sh | sudo sh -s --"), "{command}");
    assert!(command.contains(&format!("--cp-key {}", cp.fingerprint())), "{command}");
    let stored: Vec<u8> = sqlx::query_scalar("select token_hash from join_tokens").fetch_one(&pool).await.unwrap();
    assert_eq!(stored.len(), 32, "only a hash of the token is stored");

    let token = r.body["token"].as_str().unwrap();
    let paths = Paths::new(tempdir());
    let engine = FakeEngine::default();
    let config = bn_agent::enroll(&paths, &engine, &options(), &cp.url(), &cp.fingerprint(), token, None).await.unwrap();
    assert_eq!(config.cluster_id, cluster.to_string());

    // The token is spent.
    let again = bn_agent::enroll(&Paths::new(tempdir()), &engine, &options(), &cp.url(), &cp.fingerprint(), token, None).await.unwrap_err();
    assert!(format!("{again:#}").contains("BAD_TOKEN"), "{again:#}");
    assert_eq!(denied_count(&pool, "agent.connect", "BAD_TOKEN").await, 1);

    let agent = start_agent(&paths, options());
    eventually("the node is online with metrics", || async {
        node_text(&pool, &config.node_id, "status").await == "online" && count(&pool, "select count(*) from node_metrics").await > 0
    })
    .await;
    eventually("the desired state is applied and reported", || async {
        agent.store.applied().unwrap().revision >= 1 && node_text(&pool, &config.node_id, "reported_revision").await == "1"
    })
    .await;
    assert!(!agent.store.applied().unwrap().holding);
    eventually("acknowledged items leave the outbox", || async { agent.store.outbox_bytes().unwrap() < 1024 }).await;

    let nodes = owner.get(&format!("/api/v1/clusters/{cluster}/nodes")).await;
    assert_eq!(nodes.body[0]["status"], "online", "{:?}", nodes.body);
    assert_eq!(nodes.body[0]["agent_version"], "1.0.0");
    let metrics = owner.get(&format!("/api/v1/clusters/{cluster}/nodes/{}/metrics", config.node_id)).await;
    assert!(!metrics.body.as_array().unwrap().is_empty());
    assert_eq!(count(&pool, "select count(*) from audit_events where action = 'node.enroll' and outcome = 'success'").await, 1);
    agent.stop().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_refuses_a_control_plane_with_another_key_before_sending_its_token(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let token = cp.token(&mut owner, cluster).await;
    let wrong = fingerprint(SigningKey::from_bytes(&[3; 32]).verifying_key().as_bytes());

    let error =
        bn_agent::enroll(&Paths::new(tempdir()), &FakeEngine::default(), &options(), &cp.url(), &wrong, &token, None).await.unwrap_err();
    assert!(format!("{error:#}").contains("not the control plane this node trusts"), "{error:#}");
    assert_eq!(count(&pool, "select count(*) from join_tokens where used_at is not null").await, 0);
    assert_eq!(count(&pool, "select count(*) from nodes").await, 0);

    // An enrolled agent pins the key the same way.
    let (paths, mut config) = cp.enroll(&mut owner, cluster).await;
    config.cp_key = wrong;
    config.save(&paths).unwrap();
    let agent = start_agent(&paths, options());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(node_text(&pool, &config.node_id, "status").await, "offline");
    assert!(agent.store.desired().unwrap().is_none());
    agent.stop().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn forged_replayed_skewed_misaddressed_and_revoked_handshakes_are_refused(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, config) = cp.enroll(&mut owner, cluster).await;
    let me = key_of(&paths);

    let forged = NodeKey { key: SigningKey::from_bytes(&[5; 32]), node_id: me.node_id.clone() };
    assert_eq!(rejection(handshake(&cp, &forged, 1, 0).await.1), "BAD_SIGNATURE");

    let (_, accepted, signature) = handshake(&cp, &me, 1, 0).await;
    assert!(matches!(accepted, Ok(Payload::Welcome(_))));
    // The same signature against a new connection: the nonce has changed.
    let mut socket = dial(&cp).await;
    conn::authenticate_server(&mut socket, hello(&cp, &me.node_id, 1), &cp.fingerprint()).await.unwrap();
    socket.send(Payload::Auth(AgentAuth { timestamp_unix: chrono::Utc::now().timestamp(), signature })).await.unwrap();
    assert_eq!(rejection(socket.expect().await), "BAD_SIGNATURE");

    assert_eq!(rejection(handshake(&cp, &me, 1, 3600).await.1), "CLOCK_SKEW");
    // A stranger cannot make the control plane buffer a large frame.
    let mut socket = dial(&cp).await;
    let mut huge = hello(&cp, &me.node_id, 1);
    huge.agent_version = "x".repeat(2 * bn_proto::MAX_AGENT_FRAME_BYTES);
    let _ = socket.send(Payload::Hello(huge)).await;
    assert!(socket.expect().await.is_err());

    // A newer agent is turned away before it is even challenged.
    let mut socket = dial(&cp).await;
    let answer = conn::authenticate_server(&mut socket, hello(&cp, &me.node_id, 2), &cp.fingerprint()).await;
    assert!(matches!(answer, Err(ConnectionError::Rejected { ref code, .. }) if code == "AGENT_TOO_NEW"));

    let mut socket = dial(&cp).await;
    let mut elsewhere = hello(&cp, &me.node_id, 1);
    elsewhere.server_host = "evil.example.com".into();
    let answer = conn::authenticate_server(&mut socket, elsewhere, &cp.fingerprint()).await;
    assert!(matches!(answer, Err(ConnectionError::Rejected { ref code, .. }) if code == "WRONG_HOST"));

    let stranger = NodeKey { key: me.key.clone(), node_id: Uuid::new_v4().to_string() };
    assert_eq!(rejection(handshake(&cp, &stranger, 1, 0).await.1), "UNKNOWN_NODE");

    // Revocation closes the live session and refuses the next one.
    let mut live = Raw::connect(&cp, &paths).await;
    let path = format!("/api/v1/clusters/{cluster}/nodes/{}/revoke", config.node_id);
    assert_eq!(owner.post(&path, json!({})).await.status, StatusCode::NO_CONTENT);
    let closed = tokio::time::timeout(Duration::from_secs(2), async { while live.socket.next().await.is_ok() {} }).await;
    assert!(closed.is_ok(), "the session of a revoked node stays open");
    assert_eq!(rejection(handshake(&cp, &me, 1, 0).await.1), "REVOKED");
    assert_eq!(node_text(&pool, &config.node_id, "status").await, "revoked");
    for reason in ["BAD_SIGNATURE", "CLOCK_SKEW", "AGENT_TOO_NEW", "WRONG_HOST", "UNKNOWN_NODE", "REVOKED"] {
        assert!(denied_count(&pool, "agent.connect", reason).await >= 1, "{reason} was not audited");
    }
}

// --- Authorisation -------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn nodes_may_only_speak_for_themselves_and_only_the_leader_for_the_swarm(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let (prod, other) = (cp.cluster(&mut owner, "prod").await, cp.cluster(&mut owner, "other").await);
    let (paths, config) = cp.enroll(&mut owner, prod).await;
    let (_, foreign) = cp.enroll(&mut owner, other).await;
    let job: Uuid = sqlx::query_scalar(
        "insert into node_jobs (cluster_id, node_id, kind, status, sent_at) values ($1, $2::uuid, 'self_update', 'sent', now()) returning id",
    )
    .bind(other)
    .bind(&foreign.node_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    let mut node = Raw::connect(&cp, &paths).await;
    node.send(Payload::SwarmJoinTokens(SwarmJoinTokens {
        worker: "w".into(),
        manager: "m".into(),
        manager_addr: "a".into(),
        swarm_id: "s".into(),
    }))
    .await;
    node.send(Payload::JobResult(JobResult {
        item_id: Uuid::new_v4().to_string(),
        job_id: job.to_string(),
        success: true,
        ..Default::default()
    }))
    .await;
    // A worker claiming to lead the Swarm is not believed.
    let claim = Heartbeat {
        swarm: Some(SwarmStatus { active: true, node_id: "x".into(), manager: true, leader: true, drained: false }),
        applied: None,
    };
    node.send(Payload::Heartbeat(claim.clone())).await;
    eventually("both refusals are audited", || async {
        count(&pool, "select count(*) from audit_events where action = 'agent.message' and outcome = 'denied'").await == 2
    })
    .await;
    assert_eq!(count(&pool, "select count(*) from node_jobs where status = 'sent'").await, 1, "another cluster's job is untouched");
    assert_eq!(count(&pool, "select count(*) from clusters where leader_node_id is not null").await, 0);

    // Once the control plane has made it a manager, its claim counts and join tokens are accepted.
    sqlx::query("update nodes set swarm_role = 'manager' where id = $1::uuid").bind(&config.node_id).execute(&pool).await.unwrap();
    node.send(Payload::Heartbeat(claim)).await;
    eventually("the leader is recorded", || async {
        count(&pool, "select count(*) from clusters where leader_node_id is not null").await == 1
    })
    .await;
    node.send(Payload::SwarmJoinTokens(Default::default())).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count(&pool, "select count(*) from audit_events where action = 'agent.message'").await, 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn cluster_routes_are_scoped_and_removal_needs_reauthentication(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let (prod, other) = (cp.cluster(&mut owner, "prod").await, cp.cluster(&mut owner, "other").await);
    let (_, node) = cp.enroll(&mut owner, other).await;
    let (mut viewer, viewer_id) = signed_in(&cp.app, "viewer@example.com", None).await;
    sqlx::query("insert into memberships (user_id, scope, scope_id, role) values ($1, 'cluster', $2, 'viewer')")
        .bind(viewer_id)
        .bind(prod)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(viewer.get("/api/v1/clusters").await.body.as_array().unwrap().len(), 1, "only their cluster");
    assert_eq!(viewer.get(&format!("/api/v1/clusters/{prod}/nodes")).await.status, StatusCode::OK);
    for path in [format!("/api/v1/clusters/{other}"), format!("/api/v1/clusters/{other}/nodes")] {
        assert_eq!(viewer.get(&path).await.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(viewer.post(&format!("/api/v1/clusters/{prod}/join-tokens"), json!({})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(viewer.post("/api/v1/clusters", json!({ "name": "x" })).await.status, StatusCode::FORBIDDEN);
    // A node id from another cluster does not borrow the permission on this one.
    let borrowed = format!("/api/v1/clusters/{prod}/nodes/{}", node.node_id);
    assert_eq!(viewer.get(&borrowed).await.status, StatusCode::NOT_FOUND);
    assert_eq!(owner.post(&format!("{borrowed}/revoke"), json!({})).await.status, StatusCode::NOT_FOUND);

    sqlx::query("update sessions set last_verified_at = now() - interval '10 minutes'").execute(&pool).await.unwrap();
    let stale = owner.delete(&format!("/api/v1/clusters/{other}")).await;
    assert_eq!((stale.status, stale.code()), (StatusCode::FORBIDDEN, "REAUTH_REQUIRED"));
    assert_eq!(owner.post("/api/v1/auth/reauth", json!({ "password": PASSWORD })).await.status, StatusCode::NO_CONTENT);
    assert_eq!(owner.delete(&format!("/api/v1/clusters/{other}")).await.status, StatusCode::NO_CONTENT);
    assert_eq!(count(&pool, "select count(*) from nodes").await, 0);
    assert_eq!(count(&pool, "select count(*) from audit_events where action = 'cluster.delete' and outcome = 'success'").await, 1);
}

// --- Outages and restores ------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn everything_queued_during_an_outage_arrives_exactly_once(pool: PgPool) {
    let mut cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, config) = cp.enroll(&mut owner, cluster).await;
    let agent = start_agent(&paths, options());
    eventually("online", || async { node_text(&pool, &config.node_id, "status").await == "online" }).await;

    cp.stop();
    let ids: Vec<String> = (0..100).map(|_| Uuid::new_v4().to_string()).collect();
    let event = |id: &String| {
        Item::Event(AgentEvent {
            item_id: id.clone(),
            kind: "test.event".into(),
            at_unix_ms: chrono::Utc::now().timestamp_millis(),
            data_json: "{}".into(),
        })
    };
    for id in &ids {
        agent.store.push(event(id)).unwrap();
    }
    cp.restart().await;
    const STORED: &str = "select count(*) from agent_events where kind = 'test.event'";
    eventually("all events are delivered", || async { count(&pool, STORED).await == 100 }).await;

    // Redelivery of something already stored changes nothing.
    for id in ids.iter().take(10) {
        agent.store.push(event(id)).unwrap();
    }
    eventually("the repeats are acknowledged", || async { agent.store.outbox_bytes().unwrap() < 1024 }).await;
    assert_eq!(count(&pool, STORED).await, 100);
    agent.stop().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_restored_control_plane_makes_agents_hold_until_an_admin_confirms(pool: PgPool) {
    let mut cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, config) = cp.enroll(&mut owner, cluster).await;
    let agent = start_agent(&paths, options());
    eventually("first state applied", || async { agent.store.applied().unwrap().revision >= 1 }).await;
    let first_epoch = agent.store.applied().unwrap().epoch;

    // What `controlplane admin new-epoch` and a restart do after restoring a backup.
    cp.stop();
    cluster::rotate_epoch(&pool).await.unwrap();
    cp.restart().await;
    eventually("the agent holds", || async {
        let applied = agent.store.applied().unwrap();
        applied.epoch != first_epoch && applied.holding
    })
    .await;
    eventually("the control plane sees it", || async { node_text(&pool, &config.node_id, "holding").await == "true" }).await;

    let mut owner = cp.owner().await;
    let view = owner.get(&format!("/api/v1/clusters/{cluster}")).await;
    assert_eq!(view.body["pending_adoption"], true, "{:?}", view.body);
    let revoke = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{}/revoke", config.node_id), json!({})).await;
    assert_eq!((revoke.status, revoke.code()), (StatusCode::CONFLICT, "ADOPTION_PENDING"));
    let delete = owner.delete(&format!("/api/v1/clusters/{cluster}")).await;
    assert_eq!((delete.status, delete.code()), (StatusCode::CONFLICT, "ADOPTION_PENDING"));

    assert_eq!(owner.post(&format!("/api/v1/clusters/{cluster}/confirm-epoch"), json!({})).await.status, StatusCode::NO_CONTENT);
    eventually("the hold is released", || async { !agent.store.applied().unwrap().holding }).await;
    assert_eq!(owner.get(&format!("/api/v1/clusters/{cluster}")).await.body["pending_adoption"], false);
    agent.stop().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn silent_nodes_go_offline_and_alarms_fire_once(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, config) = cp.enroll(&mut owner, cluster).await;
    const EVENTS: &str = "select count(*) from graphile_worker._private_jobs j where j.payload->>'kind' = ";
    let events = |kind: &str| {
        let sql = format!("{EVENTS}'{kind}'");
        let pool = pool.clone();
        async move { sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)).fetch_one(&pool).await.unwrap() }
    };

    let mut node = Raw::connect(&cp, &paths).await;
    let sample = |used: u64| {
        Payload::Metrics(Metrics {
            item_id: Uuid::new_v4().to_string(),
            at_unix_ms: chrono::Utc::now().timestamp_millis(),
            disk_used_bytes: used,
            disk_total_bytes: 100,
            ..Default::default()
        })
    };
    for used in [95, 96, 88, 97] {
        node.send(sample(used)).await;
        node.receive(|p| matches!(p, Payload::Ack(_)).then_some(())).await.expect("an ack");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(events("node.disk_high").await, 1, "88% does not clear the alarm");
    for used in [50, 99] {
        node.send(sample(used)).await;
        node.receive(|p| matches!(p, Payload::Ack(_)).then_some(())).await.expect("an ack");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(events("node.disk_high").await, 2, "it fires again after clearing");

    assert_eq!(monitor::mark_offline(&cp.state, 3600).await.unwrap(), 0);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(monitor::mark_offline(&cp.state, 1).await.unwrap(), 1);
    assert_eq!(monitor::mark_offline(&cp.state, 1).await.unwrap(), 0);
    assert_eq!(events("node.offline").await, 1);
    assert_eq!(node_text(&pool, &config.node_id, "status").await, "offline");

    // A new source address waits for an admin.
    let info = Default::default();
    bn_cp::node::connected(&pool, config.node_id.parse().unwrap(), "1.0.0", 1, &info, Some("198.51.100.9")).await.unwrap();
    bn_cp::node::connected(&pool, config.node_id.parse().unwrap(), "1.0.0", 1, &info, Some("198.51.100.9")).await.unwrap();
    assert_eq!(node_text(&pool, &config.node_id, "public_ip").await, "127.0.0.1");
    assert_eq!(node_text(&pool, &config.node_id, "pending_public_ip").await, "198.51.100.9");
    assert_eq!(events("node.ip_change_pending").await, 1);
    let path = format!("/api/v1/clusters/{cluster}/nodes/{}/confirm-ip", config.node_id);
    assert_eq!(owner.post(&path, json!({})).await.status, StatusCode::NO_CONTENT);
    assert_eq!(node_text(&pool, &config.node_id, "public_ip").await, "198.51.100.9");
    assert_eq!(owner.post(&path, json!({})).await.status, StatusCode::NOT_FOUND);
}

// --- Updates -------------------------------------------------------------------------------

#[sqlx::test(migrations = "../../migrations")]
async fn a_rollout_updates_one_node_at_a_time_leader_last_and_stops_on_failure(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (leader_paths, leader) = cp.enroll(&mut owner, cluster).await;
    let (worker_paths, _) = cp.enroll(&mut owner, cluster).await;
    sqlx::query("update nodes set swarm_role = 'manager' where id = $1::uuid").bind(&leader.node_id).execute(&pool).await.unwrap();
    sqlx::query("update clusters set leader_node_id = $1::uuid").bind(&leader.node_id).execute(&pool).await.unwrap();
    let mut leader = Raw::connect(&cp, &leader_paths).await;
    let mut worker = Raw::connect(&cp, &worker_paths).await;
    eventually("both online", || async {
        count(&pool, "select count(*) from nodes where status = 'online' and agent_version = '1.0.0'").await == 2
    })
    .await;

    let update = |p: Payload| if let Payload::SelfUpdate(u) = p { Some(u) } else { None };
    let path = format!("/api/v1/clusters/{cluster}/agent-update");
    assert_eq!(owner.post(&path, json!({ "version": "2.0.0" })).await.status, StatusCode::ACCEPTED);
    assert_eq!(owner.post(&path, json!({ "version": "2.0.0" })).await.status, StatusCode::CONFLICT);
    let first = worker.receive(update).await.expect("the worker is updated first");
    assert_eq!(first.version, "2.0.0");
    assert_eq!(count(&pool, "select count(*) from node_jobs").await, 1, "one node at a time");

    // Coming back on the new version is not success yet: the release may still fail to reconcile
    // and be rolled back, so only the agent's own result ends the job.
    drop(worker);
    let (socket, answer, _) = {
        let who = key_of(&worker_paths);
        let mut socket = dial(&cp).await;
        let mut greeting = hello(&cp, &who.node_id, 1);
        greeting.agent_version = "2.0.0".into();
        let verified = conn::authenticate_server(&mut socket, greeting, &cp.fingerprint()).await.unwrap();
        let timestamp = chrono::Utc::now().timestamp();
        let message = agent_transcript(&verified.challenge.server_nonce, &who.node_id, &cp.addr.to_string(), timestamp);
        let signature = who.key.sign(&message).to_bytes().to_vec();
        socket.send(Payload::Auth(AgentAuth { timestamp_unix: timestamp, signature: signature.clone() })).await.unwrap();
        let answer = socket.expect().await;
        (socket, answer, signature)
    };
    assert!(matches!(answer, Ok(Payload::Welcome(_))), "{answer:?}");
    let mut worker = Raw { socket };
    let repeated = worker.receive(update).await.expect("the unfinished job is sent again");
    assert_eq!(repeated.job_id, first.job_id);
    rollout::tick(&cp.state).await.unwrap();
    assert_eq!(count(&pool, "select count(*) from node_jobs where status = 'sent'").await, 1);
    assert!(leader.receive(update).await.is_none(), "the next node waits for the result");

    worker
        .send(Payload::JobResult(JobResult {
            item_id: Uuid::new_v4().to_string(),
            job_id: first.job_id,
            success: false,
            exit_code: 1,
            message: "did not come up".into(),
            ..Default::default()
        }))
        .await;
    eventually("the rollout stops", || async {
        count(&pool, "select count(*) from clusters where agent_rollout_state = 'failed'").await == 1
    })
    .await;
    rollout::tick(&cp.state).await.unwrap();
    assert!(leader.receive(update).await.is_none(), "the leader is never touched after a failure");
    let view = owner.get(&format!("/api/v1/clusters/{cluster}")).await;
    assert_eq!(view.body["agent_rollout_error"], "did not come up");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_node_that_vanishes_does_not_leave_a_rollout_running_for_ever(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (_, config) = cp.enroll(&mut owner, cluster).await;
    // Still listed as online, but with no session to send the job to.
    sqlx::query("update nodes set status = 'online', agent_version = '1.0.0' where id = $1::uuid")
        .bind(&config.node_id)
        .execute(&pool)
        .await
        .unwrap();
    let path = format!("/api/v1/clusters/{cluster}/agent-update");
    assert_eq!(owner.post(&path, json!({ "version": "2.0.0" })).await.status, StatusCode::ACCEPTED);
    assert_eq!(count(&pool, "select count(*) from node_jobs where status = 'queued'").await, 1);

    sqlx::query("update node_jobs set created_at = now() - interval '6 minutes'").execute(&pool).await.unwrap();
    rollout::tick(&cp.state).await.unwrap();
    assert_eq!(count(&pool, "select count(*) from clusters where agent_rollout_state = 'failed'").await, 1);
    assert_eq!(owner.post(&path, json!({ "version": "2.0.0" })).await.status, StatusCode::ACCEPTED, "it can be started again");
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_agent_two_protocols_behind_is_only_told_to_update_and_does(pool: PgPool) {
    let releases = FakeReleases::start().await;
    releases.publish("9.9.9", b"the new agent", &format!("bennghe-agent version:9.9.9 arch:{}", std::env::consts::ARCH));
    let cp = Cp::start_with(
        pool.clone(),
        Setup { protocol: Some(3), release_base: Some(releases.base_url()), agent_version: Some("9.9.9".into()) },
    )
    .await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, config) = cp.enroll(&mut owner, cluster).await;

    let (_, answer, _) = handshake(&cp, &key_of(&paths), 1, 0).await;
    assert!(matches!(answer, Ok(Payload::Welcome(w)) if w.level == SupportLevel::UpdateOnly as i32));

    std::fs::create_dir_all(paths.bin_dir()).unwrap();
    std::fs::write(paths.binary(), b"the old agent").unwrap();
    let old = Options { release_key: Some(releases.public_key()), ..options() };
    let agent = start_agent(&paths, old);
    let Running { store, stop: _stop, task } = agent;
    let exit = tokio::time::timeout(Duration::from_secs(15), task).await.expect("restarts").unwrap().unwrap();
    assert_eq!(exit, Exit::Restart);
    assert_eq!(std::fs::read(paths.binary()).unwrap(), b"the new agent");
    assert!(paths.update_pending().exists());
    assert!(store.desired().unwrap().is_none(), "an outdated agent receives no desired state");
    // The database holds a lock on its file until every handle is gone.
    drop(store);

    // What systemd would start next.
    let new = Options { version: "9.9.9".into(), protocol_major: 3, ..options() };
    let agent = start_agent(&paths, new);
    eventually("the update is confirmed", || async {
        !paths.update_pending().exists() && count(&pool, "select count(*) from node_jobs where status = 'succeeded'").await == 1
    })
    .await;
    assert_eq!(node_text(&pool, &config.node_id, "agent_version").await, "9.9.9");
    assert!(agent.store.desired().unwrap().is_some());
    agent.stop().await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_release_that_cannot_connect_gives_up_so_it_can_be_rolled_back(pool: PgPool) {
    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (paths, _) = cp.enroll(&mut owner, cluster).await;
    cp.stop();
    std::fs::write(paths.update_pending(), json!({ "job_id": "j", "from": "0.9.0", "to": "1.0.0" }).to_string()).unwrap();

    let agent = start_agent(&paths, Options { confirm_within: Duration::from_millis(500), ..options() });
    let outcome = tokio::time::timeout(Duration::from_secs(5), agent.task).await.expect("exits").unwrap();
    assert!(outcome.unwrap_err().to_string().contains("did not confirm"));
    assert!(paths.update_pending().exists(), "left for preflight.sh to act on");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_desired_revision_moves_only_when_the_content_changes(pool: PgPool) {
    use bn_proto::agent::DesiredState;
    use prost::Message;

    let cp = Cp::start(pool.clone()).await;
    let mut owner = cp.owner().await;
    let cluster = cp.cluster(&mut owner, "prod").await;
    let (_, config) = cp.enroll(&mut owner, cluster).await;
    let node: Uuid = config.node_id.parse().unwrap();
    let build = async || {
        let signed = bn_cp::desired::build(&pool, &cp.state.identity, node).await.unwrap()?;
        Some(DesiredState::decode(signed.state.as_slice()).unwrap())
    };

    let first = build().await.unwrap();
    assert_eq!((first.revision, first.adoption_confirmed, first.cluster.is_some()), (1, true, false));
    assert_eq!(build().await.unwrap().revision, 1, "nothing changed");

    // Managers receive the cluster section; workers must never be told anything about it.
    sqlx::query("update nodes set swarm_role = 'manager' where id = $1").bind(node).execute(&pool).await.unwrap();
    let manager = build().await.unwrap();
    assert_eq!((manager.revision, manager.cluster.is_some()), (2, true));

    sqlx::query("update nodes set status = 'revoked' where id = $1").bind(node).execute(&pool).await.unwrap();
    assert!(build().await.is_none(), "a revoked node gets no instructions");
}
