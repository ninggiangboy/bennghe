// SPDX-License-Identifier: AGPL-3.0-only
//! Node-scope networking: the WireGuard mesh, the firewall and Swarm membership.
//!
//! The order matters. The interface must exist before the firewall can name it and before Swarm
//! can advertise its address, and the path MTU is measured before the first join so a node with a
//! smaller path is refused instead of silently black-holing overlay traffic.
use bn_proto::agent::{NodeSpec, swarm_spec::Action};

use super::Report;
use crate::{config::Paths, dockerx::Engine, firewall, nodeprep, swarm, wg};

/// What the node's networking converged to, alongside the changed count and errors.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub report: Report,
    pub wireguard: wg::Status,
    pub firewall_applied: bool,
    pub firewall_backend: Option<String>,
    /// One line per condition that keeps the node from being `bn.ready`.
    pub not_ready: Vec<String>,
}

/// Whether this pass is about to initialise or join a Swarm.
fn joining(spec: &NodeSpec) -> bool {
    let Some(swarm) = &spec.swarm else { return false };
    matches!(Action::try_from(swarm.action).unwrap_or(Action::Unspecified), Action::Init | Action::Join)
}

/// Applies the node's networking. Every error is collected rather than returned, because one
/// failing part must not stop the rest of the node from converging.
pub async fn apply<E: Engine>(paths: &Paths, system: &nodeprep::SystemPaths, engine: &E, spec: &NodeSpec) -> Outcome {
    let mut outcome = Outcome::default();

    // 1. Files Docker needs before it may start (boot unit, drop-in, daemon.json, registry).
    let prep = nodeprep::prepare(paths, system, spec);
    outcome.report.changed += prep.changed;
    for error in prep.errors {
        outcome.report.error(error);
    }

    // 2. WireGuard. The reflected spec is cached first so a reboot can rebuild it.
    let mut wireguard_ok = spec.wireguard.is_none();
    if let Some(wireguard) = &spec.wireguard {
        match wg::Config::from_spec(wireguard) {
            Ok(config) => {
                let required = u32::try_from(wireguard.required_mtu).unwrap_or(config.mtu);
                if joining(spec) && config.peers.iter().any(|p| p.endpoint.is_some()) {
                    let measured = wg::measure_path_mtu(&config.peers).await;
                    if let Err(e) = wg::mtu_verdict(required, &measured) {
                        outcome.report.error(e);
                    }
                }
                // Cached before the key so a platform that cannot create an interface (tests,
                // macOS) still records the last accepted spec for the boot unit.
                if let Err(e) = config.save(paths) {
                    outcome.report.error(format!("caching the WireGuard config: {e:#}"));
                }
                match wg::load_or_create_private_key(paths) {
                    Ok(key) => {
                        match wg::apply(&key, &config) {
                            Ok(()) => {
                                outcome.report.changed += 1;
                                wireguard_ok = true;
                            }
                            Err(e) => outcome.report.error(format!("{e:#}")),
                        }
                        let _ = wg::save_operator_copy(paths, &config, &key);
                        outcome.wireguard = wg::status(Some(&config)).unwrap_or_default();
                    }
                    Err(e) => {
                        outcome.report.error(format!("{e:#}"));
                        outcome.wireguard = wg::status(Some(&config)).unwrap_or_default();
                    }
                }
            }
            Err(e) => outcome.report.error(format!("WireGuard configuration: {e:#}")),
        }
    } else {
        outcome.wireguard = wg::status(None).unwrap_or_default();
    }

    // 3. Firewall. Fail closed: without applied rules the node is not ready.
    if let Some(spec) = &spec.firewall {
        match firewall::Rules::from_spec(spec) {
            Ok(rules) => match firewall::apply(paths, &rules) {
                Ok(()) => {
                    outcome.firewall_applied = true;
                    outcome.report.changed += 1;
                }
                Err(e) => outcome.report.error(format!("{e:#}")),
            },
            Err(e) => outcome.report.error(format!("firewall: {e:#}")),
        }
    }

    // 4. Swarm, after the address exists. A node that could not bring its overlay up must not
    // join, or Swarm would advertise an unreachable address.
    if let Some(spec) = &spec.swarm {
        if wireguard_ok {
            let result = swarm::apply(engine, spec).await;
            outcome.report.changed += result.changed;
            if let Some(error) = result.error {
                outcome.report.error(format!("Swarm: {error}"));
            }
        } else {
            outcome.report.error("not joining the Swarm: the WireGuard interface is not up".to_owned());
        }
    }

    // 5. Readiness. Kept here so the reported state carries the same answer the labels use.
    let backend = engine.firewall_backend().await.unwrap_or(None);
    outcome.not_ready = nodeprep::unmet(spec, &outcome.wireguard, backend.as_deref(), outcome.firewall_applied);
    if !outcome.not_ready.is_empty() {
        tracing::info!(reasons = ?outcome.not_ready, "the node is not ready");
    }
    outcome.firewall_backend = backend;
    outcome
}

#[cfg(test)]
mod tests {
    use bn_proto::agent::{FirewallSpec, SwarmSpec, WireguardSpec};

    use super::*;
    use crate::testing::FakeEngine;

    fn spec() -> NodeSpec {
        NodeSpec {
            wireguard: Some(WireguardSpec {
                interface: "bn-wg0".into(),
                address: "10.77.0.2/24".into(),
                mtu: 1420,
                listen_port: 51820,
                peers: vec![],
                required_mtu: 1420,
            }),
            firewall: Some(FirewallSpec { wireguard_port: 51820, ..Default::default() }),
            swarm: Some(SwarmSpec {
                action: Action::Init as i32,
                role: bn_proto::agent::swarm_spec::Role::Manager as i32,
                advertise_address: "10.77.0.2/24".into(),
                overlay_mtu: 1420,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn parts() -> (Paths, nodeprep::SystemPaths) {
        let base = crate::testing::tempdir();
        (Paths::new(base.join("agent")), nodeprep::SystemPaths::under(base.join("system")))
    }

    #[test]
    fn only_init_and_join_count_as_joining() {
        let mut spec = spec();
        assert!(joining(&spec));
        if let Some(swarm) = spec.swarm.as_mut() {
            swarm.action = Action::Promote as i32;
        }
        assert!(!joining(&spec));
        spec.swarm = None;
        assert!(!joining(&spec));
    }

    // Both tests below apply a real interface and real iptables rules, which exist on Linux only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_wireguard_address_is_applied_and_cached_before_the_swarm_starts() {
        let (paths, system) = parts();
        let engine = FakeEngine::default();
        let outcome = apply(&paths, &system, &engine, &spec()).await;
        assert!(wg::Config::load(&paths).unwrap().is_some(), "the spec is cached for the boot unit");
        assert!(firewall::Rules::load(&paths).unwrap().is_some(), "{:?}", outcome.report);
        assert_eq!(engine.init_args().map(|(l, _)| l).as_deref(), Some("10.77.0.2:2377"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_swarm_join_reports_a_missing_token_instead_of_joining() {
        let (paths, system) = parts();
        let engine = FakeEngine::default();
        let mut spec = spec();
        if let Some(swarm) = spec.swarm.as_mut() {
            swarm.action = Action::Join as i32;
            swarm.manager_addresses = vec!["10.77.0.1:2377".into()];
        }
        let outcome = apply(&paths, &system, &engine, &spec).await;
        assert!(outcome.report.errors.iter().any(|e| e.contains("no join token")), "{:?}", outcome.report);
        assert!(engine.join_args().is_none());
    }

    #[tokio::test]
    async fn a_node_without_an_overlay_does_not_join_the_swarm() {
        let (paths, system) = parts();
        let engine = FakeEngine::default();
        let outcome = apply(&paths, &system, &engine, &spec()).await;
        // Whatever went wrong with the interface, Swarm must not have been touched.
        if !outcome.wireguard.up {
            assert!(engine.init_args().is_none(), "{:?}", outcome.report);
            assert!(outcome.report.errors.iter().any(|e| e.contains("not joining")), "{:?}", outcome.report);
        }
    }
}
