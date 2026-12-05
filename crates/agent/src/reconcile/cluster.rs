// SPDX-License-Identifier: AGPL-3.0-only
//! Cluster scope: networks, secrets, configs and services. Only the agent on the Swarm leader
//! runs this.
//!
//! Only resources labelled `bn.managed` are touched. A resource of the same name without the label
//! belongs to someone else and is reported, not overwritten.
use std::collections::{HashMap, HashSet};

use bn_proto::agent::ClusterSpec;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Report;
use crate::dockerx::{Engine, EngineError, HASH_LABEL, Kind, MANAGED_LABEL, NetworkDefinition, Resource};

fn hash(data: &[u8]) -> String {
    Sha256::digest(data).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn labels(hash: &str, extra: &HashMap<String, String>) -> HashMap<String, String> {
    let mut labels = extra.clone();
    labels.insert(MANAGED_LABEL.into(), "true".into());
    labels.insert(HASH_LABEL.into(), hash.into());
    labels
}

/// Existing resources by name, or `None` (with an error recorded) when they cannot be listed.
async fn existing<E: Engine>(engine: &E, kind: Kind, report: &mut Report) -> Option<HashMap<String, Resource>> {
    match engine.list(kind).await {
        Ok(list) => Some(list.into_iter().map(|r| (r.name.clone(), r)).collect()),
        Err(e) => {
            report.error(format!("listing {}s: {e}", kind.as_str()));
            None
        }
    }
}

fn record(report: &mut Report, what: &str, name: &str, result: Result<(), EngineError>) {
    match result {
        Ok(()) => report.changed += 1,
        Err(e) => report.error(format!("{what} `{name}`: {e}")),
    }
}

fn service_spec(name: &str, spec_json: &[u8], hash: &str) -> Result<Value, String> {
    let mut spec: Value = serde_json::from_slice(spec_json).map_err(|e| format!("invalid service spec: {e}"))?;
    let object = spec.as_object_mut().ok_or("the service spec is not an object")?;
    object.insert("Name".into(), json!(name));
    let labels = object.entry("Labels").or_insert_with(|| json!({}));
    let labels = labels.as_object_mut().ok_or("`Labels` is not an object")?;
    labels.insert(MANAGED_LABEL.into(), json!("true"));
    labels.insert(HASH_LABEL.into(), json!(hash));
    Ok(spec)
}

async fn remove_unwanted<E: Engine>(engine: &E, kind: Kind, wanted: &HashSet<&str>, report: &mut Report) {
    let Some(current) = existing(engine, kind, report).await else { return };
    for resource in current.into_values().filter(|r| r.managed && !wanted.contains(r.name.as_str())) {
        // A network or secret still used by a stopping task fails here and is retried next pass.
        let result = engine.remove(kind, &resource.id).await;
        record(report, "removing", &resource.name, result);
    }
}

pub async fn apply_cluster<E: Engine>(engine: &E, spec: &ClusterSpec, deletions: bool) -> Report {
    let mut report = Report::default();
    let wanted_services: HashSet<&str> = spec.services.iter().map(|s| s.name.as_str()).collect();

    // Services go first: they hold the secrets and networks that may be removed afterwards.
    if deletions {
        remove_unwanted(engine, Kind::Service, &wanted_services, &mut report).await;
    }

    // The routing-mesh network must carry the cluster MTU; Docker creates it without one.
    if spec.overlay_mtu > 0 {
        match engine.ingress_mtu().await {
            Ok(Some(current)) if current == spec.overlay_mtu.to_string() => {}
            Ok(_) => match engine.recreate_ingress(u32::try_from(spec.overlay_mtu).unwrap_or(1420)).await {
                Ok(()) => report.changed += 1,
                Err(e) => report.error(format!("recreating the ingress network with the cluster MTU: {e}")),
            },
            Err(e) => report.error(format!("reading the ingress network: {e}")),
        }
    }

    // Labels the leader puts on Swarm nodes, so a service can target a ready one.
    for update in &spec.node_labels {
        match engine.set_node_labels(&update.node_id, update.labels.clone()).await {
            Ok(()) => report.changed += 1,
            Err(e) => report.error(format!("labelling Swarm node `{}`: {e}", update.node_id)),
        }
    }
    for node_id in &spec.forget_node_ids {
        match engine.forget_swarm_node(node_id).await {
            Ok(()) => report.changed += 1,
            Err(e) => report.error(format!("forgetting Swarm node `{node_id}`: {e}")),
        }
    }

    if let Some(current) = existing(engine, Kind::Network, &mut report).await {
        for network in &spec.networks {
            match current.get(&network.name) {
                Some(r) if !r.managed => report.error(format!("network `{}` exists and is not managed", network.name)),
                Some(_) => {}
                None => {
                    let definition = NetworkDefinition {
                        name: network.name.clone(),
                        labels: labels(&hash(network.name.as_bytes()), &network.labels),
                        options: network.options.clone(),
                        internal: network.internal,
                        ingress: false,
                    };
                    let result = engine.create_network(definition).await;
                    record(&mut report, "creating network", &network.name, result);
                }
            }
        }
    }

    for kind in [Kind::Secret, Kind::Config] {
        let Some(current) = existing(engine, kind, &mut report).await else { continue };
        let items: Vec<(&str, &[u8])> = match kind {
            Kind::Secret => spec.secrets.iter().map(|s| (s.name.as_str(), s.data.as_slice())).collect(),
            _ => spec.configs.iter().map(|c| (c.name.as_str(), c.data.as_slice())).collect(),
        };
        for (name, data) in items {
            let digest = hash(data);
            match current.get(name) {
                Some(r) if !r.managed => report.error(format!("{} `{name}` exists and is not managed", kind.as_str())),
                // Swarm secrets and configs cannot be changed; new content needs a new name.
                Some(r) if r.hash.as_deref() != Some(digest.as_str()) => {
                    report.error(format!("{} `{name}` has different content and cannot be changed in place", kind.as_str()));
                }
                Some(_) => {}
                None => {
                    let labels = labels(&digest, &HashMap::new());
                    let result = match kind {
                        Kind::Secret => engine.create_secret(name, data, labels).await,
                        _ => engine.create_config(name, data, labels).await,
                    };
                    record(&mut report, "creating", name, result);
                }
            }
        }
    }

    if let Some(current) = existing(engine, Kind::Service, &mut report).await {
        for service in &spec.services {
            let digest = hash(&service.spec_json);
            let desired = match service_spec(&service.name, &service.spec_json, &digest) {
                Ok(desired) => desired,
                Err(e) => {
                    report.error(format!("service `{}`: {e}", service.name));
                    continue;
                }
            };
            match current.get(&service.name) {
                Some(r) if !r.managed => report.error(format!("service `{}` exists and is not managed", service.name)),
                Some(r) if r.hash.as_deref() == Some(digest.as_str()) => {}
                // The version read just now guards against overwriting a concurrent change. On a
                // conflict the next pass looks again instead of retrying.
                Some(r) => {
                    let result = engine.update_service(&r.id, r.version, desired).await;
                    record(&mut report, "updating service", &service.name, result);
                }
                None => {
                    let result = engine.create_service(desired).await;
                    record(&mut report, "creating service", &service.name, result);
                }
            }
        }
    }

    if deletions {
        let secrets: HashSet<&str> = spec.secrets.iter().map(|s| s.name.as_str()).collect();
        let configs: HashSet<&str> = spec.configs.iter().map(|c| c.name.as_str()).collect();
        let networks: HashSet<&str> = spec.networks.iter().map(|n| n.name.as_str()).collect();
        remove_unwanted(engine, Kind::Secret, &secrets, &mut report).await;
        remove_unwanted(engine, Kind::Config, &configs, &mut report).await;
        remove_unwanted(engine, Kind::Network, &networks, &mut report).await;
    }
    report
}

#[cfg(test)]
mod tests {
    use bn_proto::agent::{NetworkSpec, SecretSpec, ServiceSpec};

    use super::*;
    use crate::testing::FakeEngine;

    fn spec(image: &str) -> ClusterSpec {
        ClusterSpec {
            networks: vec![NetworkSpec { name: "net".into(), ..Default::default() }],
            secrets: vec![SecretSpec { name: "sec".into(), data: b"s3cret".to_vec() }],
            configs: vec![],
            services: vec![ServiceSpec {
                name: "web".into(),
                spec_json: json!({ "TaskTemplate": { "ContainerSpec": { "Image": image } } }).to_string().into_bytes(),
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_ingress_network_is_recreated_once_with_the_cluster_mtu() {
        let engine = FakeEngine::leader();
        let mut spec = ClusterSpec { overlay_mtu: 1420, ..Default::default() };
        assert_eq!(apply_cluster(&engine, &spec, true).await.changed, 1, "the mesh network carries no MTU yet");
        assert_eq!(apply_cluster(&engine, &spec, true).await.changed, 0, "a second pass leaves it alone");
        assert_eq!(engine.ingress_mtu().await.unwrap().as_deref(), Some("1420"));

        spec.overlay_mtu = 1380;
        assert_eq!(apply_cluster(&engine, &spec, true).await.changed, 1, "a lower MTU forces a rebuild");
        assert_eq!(engine.ingress_mtu().await.unwrap().as_deref(), Some("1380"));
    }

    #[tokio::test]
    async fn the_leader_puts_labels_on_swarm_nodes_and_forgets_the_gone_ones() {
        let engine = FakeEngine::leader();
        let spec = ClusterSpec {
            node_labels: vec![bn_proto::agent::SwarmNodeLabels {
                node_id: "n1".into(),
                labels: std::collections::HashMap::from([("bn.ready".to_owned(), "true".to_owned())]),
            }],
            forget_node_ids: vec!["gone".into()],
            ..Default::default()
        };
        let report = apply_cluster(&engine, &spec, true).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(engine.labels("n1")["bn.ready"], "true");
        assert_eq!(engine.forgotten(), ["gone"]);
    }

    #[tokio::test]
    async fn creates_updates_and_removes_only_what_it_manages() {
        let engine = FakeEngine::leader();
        engine.add_foreign(Kind::Service, "someone-elses");

        assert_eq!(apply_cluster(&engine, &spec("nginx:1"), true).await, Report { changed: 3, errors: vec![] });
        assert_eq!(apply_cluster(&engine, &spec("nginx:1"), true).await.changed, 0, "unchanged state does nothing");

        let report = apply_cluster(&engine, &spec("nginx:2"), true).await;
        assert_eq!(report.changed, 1);
        assert_eq!(engine.service_image("web").as_deref(), Some("nginx:2"));

        let report = apply_cluster(&engine, &ClusterSpec::default(), true).await;
        assert_eq!(report.changed, 3);
        assert_eq!(engine.names(Kind::Service), ["someone-elses"]);
        assert!(engine.names(Kind::Secret).is_empty() && engine.names(Kind::Network).is_empty());
    }

    #[tokio::test]
    async fn nothing_is_removed_while_deletions_are_held() {
        let engine = FakeEngine::leader();
        apply_cluster(&engine, &spec("nginx:1"), true).await;
        assert_eq!(apply_cluster(&engine, &ClusterSpec::default(), false).await.changed, 0);
        assert_eq!(engine.names(Kind::Service), ["web"]);
        assert_eq!(engine.names(Kind::Secret), ["sec"]);
        assert_eq!(engine.names(Kind::Network), ["net"]);
    }

    #[tokio::test]
    async fn a_version_conflict_is_reported_and_not_retried_in_the_same_pass() {
        let engine = FakeEngine::leader();
        apply_cluster(&engine, &spec("nginx:1"), true).await;
        engine.conflict_next_update();
        let report = apply_cluster(&engine, &spec("nginx:2"), true).await;
        assert_eq!(engine.update_calls(), 1);
        assert!(report.errors[0].contains("changed since it was read"), "{report:?}");
        assert_eq!(apply_cluster(&engine, &spec("nginx:2"), true).await.changed, 1, "the next pass observes again");
    }

    #[tokio::test]
    async fn unmanaged_resources_with_a_wanted_name_are_left_alone() {
        let engine = FakeEngine::leader();
        engine.add_foreign(Kind::Service, "web");
        engine.add_foreign(Kind::Network, "net");
        let report = apply_cluster(&engine, &spec("nginx:1"), true).await;
        assert_eq!(report.errors.len(), 2, "{report:?}");
        assert_eq!(engine.update_calls(), 0);
    }

    #[tokio::test]
    async fn secrets_are_never_changed_in_place() {
        let engine = FakeEngine::leader();
        apply_cluster(&engine, &spec("nginx:1"), true).await;
        let mut changed = spec("nginx:1");
        changed.secrets[0].data = b"other".to_vec();
        let report = apply_cluster(&engine, &changed, true).await;
        assert_eq!(report.changed, 0);
        assert!(report.errors[0].contains("cannot be changed in place"));
    }
}
