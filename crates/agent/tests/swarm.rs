// SPDX-License-Identifier: AGPL-3.0-only
//! The reconciler against a real Docker Engine in Swarm mode. It creates and removes Swarm
//! resources, so it is ignored by default: run it only on a throwaway engine after
//! `docker swarm init`:
//!
//!   cargo nextest run -p bn-agent --test swarm --run-ignored only
use std::time::Duration;

use bn_agent::{
    dockerx::{DockerEngine, Engine, EngineError, Kind, api_supported},
    reconcile::apply_cluster,
};
use bn_proto::agent::{ClusterSpec, ConfigSpec, NetworkSpec, SecretSpec, ServiceSpec};
use serde_json::{Value, json};

fn service(replicas: u64) -> Value {
    json!({
        "Name": "bn-test-service",
        "TaskTemplate": {
            "ContainerSpec": { "Image": "alpine:3.22", "Args": ["sleep", "600"] },
            "Networks": [{ "Target": "bn-test-net" }],
        },
        "Mode": { "Replicated": { "Replicas": replicas } },
    })
}

fn spec(replicas: u64) -> ClusterSpec {
    ClusterSpec {
        networks: vec![NetworkSpec { name: "bn-test-net".into(), ..Default::default() }],
        // Every byte value, so a wrong base64 alphabet cannot go unnoticed.
        secrets: vec![SecretSpec { name: "bn-test-secret".into(), data: (0..=255).collect() }],
        configs: vec![ConfigSpec { name: "bn-test-config".into(), data: vec![0xfb, 0xff, 0xfe, b'x'] }],
        services: vec![ServiceSpec { name: "bn-test-service".into(), spec_json: service(replicas).to_string().into_bytes() }],
        ..Default::default()
    }
}

async fn names(engine: &DockerEngine, kind: Kind) -> Vec<String> {
    engine.list(kind).await.unwrap().into_iter().filter(|r| r.managed).map(|r| r.name).collect()
}

#[tokio::test]
#[ignore = "needs a throwaway Docker Engine in Swarm mode"]
async fn the_reconciler_creates_updates_and_removes_on_a_real_swarm() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let engine = DockerEngine::default();
    let version = engine.version().await.unwrap();
    assert!(api_supported(&version.api_version), "{}", version.api_version);
    let swarm = engine.swarm().await.unwrap();
    assert!(swarm.active && swarm.manager && swarm.leader, "{swarm:?}");

    let report = apply_cluster(&engine, &spec(1), true).await;
    assert_eq!((report.changed, report.errors), (4, vec![]));
    assert_eq!(names(&engine, Kind::Service).await, ["bn-test-service"]);
    assert_eq!(apply_cluster(&engine, &spec(1), true).await.changed, 0, "nothing to do the second time");

    let before = engine.list(Kind::Service).await.unwrap().into_iter().find(|r| r.name == "bn-test-service").unwrap();
    let report = apply_cluster(&engine, &spec(2), true).await;
    assert_eq!((report.changed, report.errors), (1, vec![]));
    // An update based on the old version index is rejected, and recognised as a conflict.
    let error = engine.update_service(&before.id, before.version, service(3)).await.unwrap_err();
    assert!(matches!(error, EngineError::VersionConflict), "{error}");

    let sample = engine.sample_containers().await.unwrap();
    println!("containers running: {}, memory: {} bytes", sample.running, sample.memory_bytes);

    // The network stays in use until the tasks are gone, so removal may take several passes.
    for _ in 0..60 {
        apply_cluster(&engine, &ClusterSpec::default(), true).await;
        if names(&engine, Kind::Network).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    for kind in [Kind::Service, Kind::Secret, Kind::Config, Kind::Network] {
        assert!(names(&engine, kind).await.is_empty(), "{kind:?}");
    }
}
