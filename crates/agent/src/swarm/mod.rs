// SPDX-License-Identifier: AGPL-3.0-only
//! Swarm membership: initialise, join, change a role, drain and leave.
//!
//! The control plane owns the decision (who is a manager, who drains, who leaves); the agent only
//! carries it out and reports the result. Join tokens are never stored on the node.
use bn_proto::agent::SwarmSpec;

use crate::dockerx::{Engine, SwarmView};

/// Where this node listens and advertises: its WireGuard address on Swarm's control port.
pub fn listen_address(address: &str) -> Option<String> {
    let net: ipnet::Ipv4Net = address.parse().ok()?;
    Some(format!("{}:2377", net.addr()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub changed: usize,
    pub error: Option<String>,
}

/// Applies the Swarm part of the desired state. A failure is reported, never retried blindly, and
/// the agent never leaves a Swarm on its own: only an explicit `Leave` action does that.
pub async fn apply<E: Engine>(engine: &E, spec: &SwarmSpec) -> Report {
    use bn_proto::agent::swarm_spec::Action;

    let action = Action::try_from(spec.action).unwrap_or(Action::Unspecified);
    let current = match engine.swarm().await {
        Ok(view) => view,
        Err(e) => return Report { changed: 0, error: Some(e.to_string()) },
    };
    let result = match action {
        Action::Unspecified => Ok(0),
        Action::Init => init(engine, spec, &current).await,
        Action::Join => join(engine, spec, &current).await,
        Action::Promote => role(engine, &current, "manager").await,
        Action::Demote => role(engine, &current, "worker").await,
        // A node cannot drain or leave before it has joined; the control plane never asks.
        Action::Drain => availability(engine, &current, "drain").await,
        Action::Activate => availability(engine, &current, "active").await,
        Action::Leave => leave(engine, &current).await,
    };
    match result {
        Ok(changed) => Report { changed, error: None },
        Err(e) => Report { changed: 0, error: Some(e) },
    }
}

fn node_id(view: &SwarmView) -> Result<&str, String> {
    if view.node_id.is_empty() { Err("this node has not joined a Swarm yet".into()) } else { Ok(&view.node_id) }
}

async fn init<E: Engine>(engine: &E, spec: &SwarmSpec, current: &SwarmView) -> Result<usize, String> {
    if current.active {
        return Ok(0);
    }
    let Some(listen) = listen_address(&spec.advertise_address) else {
        return Err(format!("`{}` is not a usable advertise address", spec.advertise_address));
    };
    engine.init_swarm(&listen, &spec.advertise_address, u32::try_from(spec.overlay_mtu).ok()).await.map_err(|e| e.to_string())?;
    Ok(1)
}

async fn join<E: Engine>(engine: &E, spec: &SwarmSpec, current: &SwarmView) -> Result<usize, String> {
    if current.active {
        return Ok(0);
    }
    if spec.join_token.is_empty() {
        return Err("no join token has arrived yet".into());
    }
    let Some(listen) = listen_address(&spec.advertise_address) else {
        return Err(format!("`{}` is not a usable advertise address", spec.advertise_address));
    };
    if spec.manager_addresses.is_empty() {
        return Err("the control plane sent no manager address to join".into());
    }
    engine.join_swarm(&listen, &spec.advertise_address, &spec.manager_addresses, &spec.join_token).await.map_err(|e| e.to_string())?;
    Ok(1)
}

async fn role<E: Engine>(engine: &E, current: &SwarmView, want: &str) -> Result<usize, String> {
    let id = node_id(current)?;
    if (want == "manager") == current.manager {
        return Ok(0);
    }
    engine.set_node_role(id, want).await.map_err(|e| e.to_string())?;
    Ok(1)
}

async fn availability<E: Engine>(engine: &E, current: &SwarmView, want: &str) -> Result<usize, String> {
    let id = node_id(current)?;
    if (want == "drain") == current.drained {
        return Ok(0);
    }
    engine.set_node_availability(id, want).await.map_err(|e| e.to_string())?;
    Ok(1)
}

async fn leave<E: Engine>(engine: &E, current: &SwarmView) -> Result<usize, String> {
    if !current.active {
        return Ok(0);
    }
    // A manager that forces its way out can break quorum; the control plane demotes first.
    if current.manager {
        return Err("refusing to leave as a manager; the control plane must demote this node first".into());
    }
    engine.leave_swarm().await.map_err(|e| e.to_string())?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use bn_proto::agent::swarm_spec::{Action, Role};

    use super::*;
    use crate::testing::FakeEngine;

    #[test]
    fn addresses_use_the_wireguard_ip_with_the_swarm_port() {
        assert_eq!(listen_address("10.77.0.2/24").as_deref(), Some("10.77.0.2:2377"));
        assert_eq!(listen_address("nonsense"), None);
    }

    fn join_spec() -> SwarmSpec {
        SwarmSpec {
            action: Action::Join as i32,
            role: Role::Worker as i32,
            advertise_address: "10.77.0.2/24".into(),
            manager_addresses: vec!["10.77.0.1:2377".into()],
            ..Default::default()
        }
    }

    /// A node whose token has not arrived yet reports it instead of calling the engine with an
    /// empty token, which Docker would reject with a much less useful message.
    #[tokio::test]
    async fn a_join_without_a_token_is_reported_instead_of_attempted() {
        let engine = FakeEngine::default();
        let report = apply(&engine, &join_spec()).await;
        assert!(report.error.as_deref().is_some_and(|e| e.contains("no join token")), "{report:?}");
        assert!(engine.join_args().is_none());
    }
}
