// SPDX-License-Identifier: AGPL-3.0-only
//! Brings the machine (node scope) and, on the Swarm leader, the cluster (cluster scope) to the
//! desired state. This is the only place that creates or removes anything.
mod cluster;
mod network;
mod node;

pub use cluster::apply_cluster;
pub use network::{Outcome as NetworkOutcome, apply as apply_network};
pub use node::{apply_node, list_files};

#[derive(Debug, Default, PartialEq, Clone)]
pub struct Report {
    pub changed: usize,
    pub errors: Vec<String>,
}

impl Report {
    pub fn error(&mut self, what: impl std::fmt::Display) {
        // Bounded: the report travels to the control plane.
        if self.errors.len() < 20 {
            self.errors.push(what.to_string());
        }
    }
}
