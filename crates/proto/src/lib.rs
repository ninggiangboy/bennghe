// SPDX-License-Identifier: AGPL-3.0-only
//! Wire types of the agent protocol and the byte strings both sides sign.

pub mod v1 {
    include!(concat!(env!("OUT_DIR"), "/bn.v1.rs"));
}

pub mod agent {
    include!(concat!(env!("OUT_DIR"), "/bn.agent.v1.rs"));
}

pub mod auth;

/// Protocol version this build speaks.
pub const PROTOCOL_VERSION: v1::ProtocolVersion = v1::ProtocolVersion { major: 1, minor: 0 };

/// Path of the agent WebSocket on the control plane.
pub const AGENT_PATH: &str = "/api/agent/v1/connect";

/// Largest frame an agent accepts from the control plane (a desired state).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Largest frame the control plane accepts from an agent. Smaller than the other direction
/// because it is buffered before the sender has proved who it is.
pub const MAX_AGENT_FRAME_BYTES: usize = 1024 * 1024;

/// Largest frame accepted before the peer has proved who it is.
pub const MAX_HANDSHAKE_FRAME_BYTES: usize = 8 * 1024;

/// The WireGuard interface every node uses.
pub const WG_INTERFACE: &str = "bn-wg0";
/// Ports Swarm needs on the overlay, opened on `bn-wg0` and only there.
pub const SWARM_PORTS: &[&str] = &["2377/tcp", "7946/tcp", "7946/udp", "4789/udp"];
/// Ports the platform publishes to the internet. Traefik is the only public entry point.
pub const TRAEFIK_PORTS: &[&str] = &["80/tcp", "443/tcp"];
/// Addresses the overlay lives in, as `netpolicy` also assumes.
pub const WG_SUPERNET: (std::net::Ipv4Addr, u8) = (std::net::Ipv4Addr::new(10, 77, 0, 0), 16);

/// Seconds between WebSocket pings, short enough for proxies that cut idle connections.
pub const PING_INTERVAL_SECS: u64 = 20;

/// A connection with no traffic for this long is considered dead.
pub const IDLE_TIMEOUT_SECS: u64 = 60;

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn protocol_version_round_trips() {
        let bytes = PROTOCOL_VERSION.encode_to_vec();
        assert_eq!(v1::ProtocolVersion::decode(bytes.as_slice()).unwrap(), PROTOCOL_VERSION);
    }

    /// The update-only channel must stay readable by agents of any age, so these tags are fixed.
    #[test]
    fn frozen_envelope_field_numbers_do_not_move() {
        use agent::{Envelope, SelfUpdate, envelope::Payload};
        let update = SelfUpdate { job_id: "j".into(), version: "1.0.0".into(), base_url: "u".into() };
        let bytes = Envelope { id: 0, correlation_id: 0, payload: Some(Payload::SelfUpdate(update)) }.encode_to_vec();
        // Field 17, wire type 2 (length delimited) is the two-byte varint 0x8a 0x01.
        assert_eq!(&bytes[..2], &[0x8a, 0x01]);
    }
}
