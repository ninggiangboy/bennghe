// SPDX-License-Identifier: AGPL-3.0-only
//! Bennghe node agent.
//!
//! Everything runs on one thread and every queue has a fixed bound: the agent has to stay under
//! 10 MB of resident memory when idle.
pub mod config;
pub mod conn;
pub mod dockerx;
mod enroll;
pub mod firewall;
pub mod identity;
pub mod localstate;
pub mod metrics;
pub mod nodeprep;
pub mod reconcile;
mod runtime;
mod sdnotify;
pub mod selfupdate;
pub mod swarm;
#[cfg(feature = "testing")]
pub mod testing;
pub mod wg;

pub use enroll::enroll;
#[cfg(feature = "testing")]
pub use runtime::StoreHandle;
pub use runtime::{Agent, Exit, Options};

/// Version of this build. Release builds set `BN_VERSION`.
pub const VERSION: &str = match option_env!("BN_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Public key releases are signed with, built into release binaries. Without it the agent
/// refuses to update itself.
pub const RELEASE_KEY: Option<&str> = option_env!("BN_MINISIGN_PUBKEY");
