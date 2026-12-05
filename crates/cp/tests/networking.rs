// SPDX-License-Identifier: AGPL-3.0-only
//! Cluster networking over the HTTP API: address allocation, roles, drain, safe removal and the
//! settings that change the overlay.
mod common;

use axum::http::StatusCode;
use bn_cp::swarmctl::removal;
use common::*;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

async fn cluster(owner: &mut Client, name: &str) -> Uuid {
    let r = owner.post("/api/v1/clusters", json!({ "name": name })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["id"].as_str().unwrap().parse().unwrap()
}

/// Inserts a node directly, as enrolment would, so the API tests do not need an agent.
async fn node(pool: &PgPool, cluster: Uuid, name: &str, address: &str, role: &str) -> Uuid {
    let key = Uuid::new_v4().as_bytes().to_vec();
    sqlx::query_scalar!(
        "insert into nodes (cluster_id, name, public_key, adopted_epoch, hostname, wg_address, wg_public_key, swarm_role)
         values ($1, $2, $3, (select (value #>> '{}')::uuid from settings where key = 'cp_epoch'), $2, $4, $5, $6) returning id",
        cluster,
        name,
        key,
        address,
        "PUBKEY",
        role
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_enrolled_node_gets_a_unique_address_inside_the_cluster_subnet(pool: PgPool) {
    let app = app_with(pool.clone(), |c| c.public_domain = Some("cp.example.com".into())).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;

    // Two enrolments, as the gateway would perform them for two new nodes.
    let epoch: Uuid =
        sqlx::query_scalar("select (value #>> '{}')::uuid from settings where key = 'cp_epoch'").fetch_one(&pool).await.unwrap();
    for i in 0..2 {
        let token = owner.post(&format!("/api/v1/clusters/{cluster}/join-tokens"), json!({})).await;
        let token = token.body["token"].as_str().unwrap();
        let info = bn_proto::agent::NodeInfo { hostname: format!("web-{i}"), ..Default::default() };
        bn_cp::enroll::enroll(&pool, epoch, token, &[i as u8; 32], &info, None).await.unwrap();
    }
    let addresses: Vec<Option<String>> =
        sqlx::query_scalar("select wg_address from nodes where cluster_id = $1").bind(cluster).fetch_all(&pool).await.unwrap();
    let mut addresses: Vec<String> = addresses.into_iter().flatten().collect();
    addresses.sort();
    assert_eq!(addresses, ["10.77.0.2/24", "10.77.0.3/24"], "the gateway is reserved and the next host follows");

    let subnet: Option<String> =
        sqlx::query_scalar("select wg_subnet from clusters where id = $1").bind(cluster).fetch_one(&pool).await.unwrap();
    assert_eq!(subnet.as_deref(), Some("10.77.0.0/24"));
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_second_cluster_gets_a_different_slice_of_the_overlay(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    cluster(&mut owner, "one").await;
    cluster(&mut owner, "two").await;
    let subnets: Vec<Option<String>> =
        sqlx::query_scalar("select wg_subnet from clusters order by wg_subnet").fetch_all(&pool).await.unwrap();
    let subnets: Vec<String> = subnets.into_iter().flatten().collect();
    assert_eq!(subnets, ["10.77.0.0/24", "10.77.1.0/24"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_desired_state_carries_the_peer_list_and_the_swarm_action(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "manager").await;
    let b = node(&pool, cluster, "b", "10.77.0.3/24", "worker").await;
    sqlx::query!("update nodes set wg_public_key = 'KEYA', public_ip = '203.0.113.2' where id = $1", a).execute(&pool).await.unwrap();
    sqlx::query!("update nodes set wg_public_key = 'KEYB', public_ip = '203.0.113.3' where id = $1", b).execute(&pool).await.unwrap();

    let signed = bn_cp::desired::build(&pool, &app.state.identity, a).await.unwrap().expect("a state for a live node");
    let state: bn_proto::agent::DesiredState = prost::Message::decode(signed.state.as_slice()).unwrap();
    let spec = state.node.expect("a node section");
    let wireguard = spec.wireguard.expect("an overlay section");
    assert_eq!(wireguard.address, "10.77.0.2/24");
    assert_eq!(wireguard.mtu, 1420);
    assert_eq!(wireguard.peers.len(), 1, "a peer entry for b only");
    assert_eq!(wireguard.peers[0].public_key, "KEYB");
    assert_eq!(wireguard.peers[0].allowed_ips, ["10.77.0.3/32"]);
    let swarm = spec.swarm.expect("a Swarm section");
    assert_eq!(swarm.action, bn_proto::agent::swarm_spec::Action::Init as i32, "the first node initialises");
    assert_eq!(swarm.role, bn_proto::agent::swarm_spec::Role::Manager as i32);
    assert!(state.cluster.is_some(), "a manager receives the cluster section");

    // A worker receives no cluster section at all.
    let state: bn_proto::agent::DesiredState = prost::Message::decode(
        bn_cp::desired::build(&pool, &app.state.identity, b).await.unwrap().expect("a state for a live node").state.as_slice(),
    )
    .unwrap();
    assert!(state.cluster.is_none());
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_join_token_is_stored_encrypted_and_used_by_the_next_join(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "manager").await;
    let _m2 = node(&pool, cluster, "m2", "10.77.0.3/24", "manager").await;
    let _m3 = node(&pool, cluster, "m3", "10.77.0.4/24", "manager").await;
    sqlx::query!("update clusters set swarm_id = 'swarm-1' where id = $1", cluster).execute(&pool).await.unwrap();

    let b = node(&pool, cluster, "b", "10.77.0.5/24", "worker").await;
    // The leader reports the tokens over the agent channel; here they are stored the same way.
    let aad = format!("clusters:swarm_tokens:{cluster}");
    let worker = app.state.secrets.seal(&aad, b"SWMTKN-worker").unwrap();
    let manager = app.state.secrets.seal(&aad, b"SWMTKN-manager").unwrap();
    sqlx::query!(
        "update clusters set swarm_token_key_id = $2, swarm_worker_token = $3, swarm_manager_token = $4 where id = $1",
        cluster,
        worker.key_id,
        worker.data,
        manager.data
    )
    .execute(&pool)
    .await
    .unwrap();
    let stored: Vec<u8> =
        sqlx::query_scalar("select swarm_worker_token from clusters where id = $1").bind(cluster).fetch_one(&pool).await.unwrap();
    assert!(!stored.windows(11).any(|w| w == b"SWMTKN-work"), "the token is not stored in the clear");

    let signed = bn_cp::desired::build_with(&pool, &app.state.identity, Some(&app.state), b).await.unwrap().unwrap();
    let state: bn_proto::agent::DesiredState = prost::Message::decode(signed.state.as_slice()).unwrap();
    let swarm = state.node.unwrap().swarm.unwrap();
    assert_eq!(swarm.action, bn_proto::agent::swarm_spec::Action::Join as i32);
    assert_eq!(swarm.join_token, "SWMTKN-worker");
    assert_eq!(swarm.manager_addresses, ["10.77.0.2:2377", "10.77.0.3:2377", "10.77.0.4:2377"]);

    let _ = a;
}

#[sqlx::test(migrations = "../../migrations")]
async fn promoting_and_demoting_respects_the_manager_floor(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "manager").await;
    let b = node(&pool, cluster, "b", "10.77.0.3/24", "manager").await;
    let c = node(&pool, cluster, "c", "10.77.0.4/24", "worker").await;

    // Two managers exist; promoting c makes three, which is the floor.
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{c}/role"), json!({ "role": "manager" })).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{c}/role"), json!({ "role": "worker" })).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "three is the floor");

    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/role"), json!({ "role": "worker" })).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
    let managers: i64 = sqlx::query_scalar("select count(*) from nodes where cluster_id = $1 and swarm_role = 'manager'")
        .bind(cluster)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(managers, 3, "neither demote was allowed to drop below three");

    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/role"), json!({ "role": "supervisor" })).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let _ = b;
}

#[sqlx::test(migrations = "../../migrations")]
async fn draining_is_recorded_and_pushed_to_the_node(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "worker").await;
    sqlx::query!("update clusters set swarm_id = 'swarm-1' where id = $1", cluster).execute(&pool).await.unwrap();
    sqlx::query!("update nodes set swarm_active = true where id = $1", a).execute(&pool).await.unwrap();
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/drain"), json!({ "drain": true })).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
    let availability: String = sqlx::query_scalar("select availability from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(availability, "drain");
    let signed = bn_cp::desired::build(&pool, &app.state.identity, a).await.unwrap().unwrap();
    let state: bn_proto::agent::DesiredState = prost::Message::decode(signed.state.as_slice()).unwrap();
    assert_eq!(state.node.unwrap().swarm.unwrap().action, bn_proto::agent::swarm_spec::Action::Drain as i32);
}

#[sqlx::test(migrations = "../../migrations")]
async fn removing_a_busy_node_needs_its_name_typed(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "busy", "10.77.0.2/24", "worker").await;
    sqlx::query!(
        "insert into swarm_nodes (cluster_id, swarm_node_id, hostname, address, tasks_running) values ($1, 'sn', 'busy', '10.77.0.2', 2)",
        cluster
    )
    .execute(&pool)
    .await
    .unwrap();

    let preflight = owner.get(&format!("/api/v1/clusters/{cluster}/nodes/{a}/removal-preflight")).await;
    assert_eq!(preflight.status, StatusCode::OK);
    assert_eq!(preflight.body["blocked"], true);

    let r =
        owner.send(axum::http::Method::DELETE, &format!("/api/v1/clusters/{cluster}/nodes/{a}"), Some(json!({ "confirmation": "" }))).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "an unconfirmed removal must not start");
    // A removal via the API needs a fresh password check, which a new client does not have.
    let status: String = sqlx::query_scalar("select status from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_ne!(status, "removing", "the refused removal did not start");

    // Moving the tasks away unblocks it.
    sqlx::query!("update swarm_nodes set tasks_running = 0 where cluster_id = $1", cluster).execute(&pool).await.unwrap();
    let preflight = owner.get(&format!("/api/v1/clusters/{cluster}/nodes/{a}/removal-preflight")).await;
    assert_eq!(preflight.body["blocked"], false, "{:?}", preflight.body);
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_removal_state_machine_drains_demotes_leaves_and_forgets(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "manager").await;
    sqlx::query!("update nodes set status = 'removing' where id = $1", a).execute(&pool).await.unwrap();
    sqlx::query!(
        "insert into node_removals (node_id, cluster_id, step, drain_deadline) values ($1, $2, 'drain', now() + interval '10 minutes')",
        a,
        cluster
    )
    .execute(&pool)
    .await
    .unwrap();

    // Draining not finished: nothing moves.
    removal::tick(&app.state).await.unwrap();
    let step: String = sqlx::query_scalar("select step from node_removals where node_id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(step, "drain");

    // The agent reports the drain complete; a manager is demoted next.
    sqlx::query!("update nodes set drained = true where id = $1", a).execute(&pool).await.unwrap();
    removal::tick(&app.state).await.unwrap();
    let step: String = sqlx::query_scalar("select step from node_removals where node_id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(step, "demote");
    let role: String = sqlx::query_scalar("select swarm_role from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(role, "worker", "demoted before it is asked to leave");

    // The node leaves, then it is forgotten.
    sqlx::query!("update nodes set swarm_active = false where id = $1", a).execute(&pool).await.unwrap();
    removal::tick(&app.state).await.unwrap();
    removal::tick(&app.state).await.unwrap();
    let removed: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select removed_at from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert!(removed.is_some(), "the node is finally gone");
    let status: String = sqlx::query_scalar("select status from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "revoked");
    let left: Option<i64> =
        sqlx::query_scalar("select count(*) from node_removals where node_id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(left, Some(0));
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_drain_that_never_finishes_stops_with_a_reason(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "worker").await;
    sqlx::query!("update nodes set status = 'removing' where id = $1", a).execute(&pool).await.unwrap();
    sqlx::query!(
        "insert into node_removals (node_id, cluster_id, step, drain_deadline) values ($1, $2, 'drain', now() - interval '1 minute')",
        a,
        cluster
    )
    .execute(&pool)
    .await
    .unwrap();
    removal::tick(&app.state).await.unwrap();
    let error: Option<String> =
        sqlx::query_scalar("select error from node_removals where node_id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert!(error.as_deref().is_some_and(|e| e.contains("ten minutes")), "{error:?}");
    let status: String = sqlx::query_scalar("select status from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(status, "online", "the node is returned to normal use");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_mtu_can_be_lowered_but_not_above_the_default(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/mtu"), json!({ "mtu": 1380 })).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{:?}", r.body);
    let mtu: i32 = sqlx::query_scalar("select wg_mtu from clusters where id = $1").bind(cluster).fetch_one(&pool).await.unwrap();
    assert_eq!(mtu, 1380);

    let r = owner.post(&format!("/api/v1/clusters/{cluster}/mtu"), json!({ "mtu": 1500 })).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/mtu"), json!({ "mtu": 500 })).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_endpoint_override_must_be_an_address(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "worker").await;
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/wg-endpoint"), json!({ "endpoint": "not an address" })).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = owner.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/wg-endpoint"), json!({ "endpoint": "203.0.113.7:51820" })).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let endpoint: Option<String> =
        sqlx::query_scalar("select wg_endpoint from nodes where id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(endpoint.as_deref(), Some("203.0.113.7:51820"));
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_viewer_cannot_change_the_cluster(pool: PgPool) {
    let app = app(pool.clone()).await;
    let (mut owner, _) = signed_in(&app, "owner@example.com", Some("owner")).await;
    let cluster = cluster(&mut owner, "prod").await;
    let a = node(&pool, cluster, "a", "10.77.0.2/24", "worker").await;
    // A viewer in the cluster.
    let (mut viewer, viewer_id) = signed_in(&app, "viewer@example.com", None).await;
    let scope = cluster.to_string();
    sqlx::query!("insert into memberships (user_id, scope, scope_id, role) values ($1, 'cluster', $2, 'viewer')", viewer_id, cluster)
        .execute(&pool)
        .await
        .unwrap();
    let _ = (scope, a);
    let r = viewer.post(&format!("/api/v1/clusters/{cluster}/nodes/{a}/drain"), json!({ "drain": true })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(denied_count(&pool, "node.drain", "insufficient_role").await, 1);
}
