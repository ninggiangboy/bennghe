// SPDX-License-Identifier: AGPL-3.0-only
//! The byte strings that are signed during the handshake and for desired state. Both sides build
//! them here, so they cannot drift apart.
//!
//! Every message starts with a context string (domain separation) and every field is length
//! prefixed, so one signature can never be read as another message.
use sha2::{Digest, Sha256};

const AGENT_AUTH: &str = "bn-agent-auth-v1";
const AGENT_ENROLL: &str = "bn-agent-enroll-v1";
const CP_AUTH: &str = "bn-cp-auth-v1";
const DESIRED_STATE: &str = "bn-desired-state-v1";

/// Largest clock difference accepted in `AgentAuth.timestamp_unix`.
pub const MAX_CLOCK_SKEW_SECS: i64 = 300;

pub const NONCE_LEN: usize = 32;

fn transcript(context: &str, fields: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in std::iter::once(&context.as_bytes()).chain(fields) {
        out.extend_from_slice(&(field.len() as u64).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

/// What the control plane signs to prove its identity to an agent.
pub fn cp_transcript(agent_nonce: &[u8], server_nonce: &[u8], agent_id: &str, server_host: &str, protocol_major: u32) -> Vec<u8> {
    transcript(CP_AUTH, &[agent_nonce, server_nonce, agent_id.as_bytes(), server_host.as_bytes(), &protocol_major.to_be_bytes()])
}

/// What an enrolled agent signs to authenticate.
pub fn agent_transcript(server_nonce: &[u8], agent_id: &str, server_host: &str, timestamp_unix: i64) -> Vec<u8> {
    transcript(AGENT_AUTH, &[server_nonce, agent_id.as_bytes(), server_host.as_bytes(), &timestamp_unix.to_be_bytes()])
}

/// What a new agent signs to show it holds the key it is registering.
pub fn enroll_transcript(server_nonce: &[u8], public_key: &[u8], server_host: &str, token: &str) -> Vec<u8> {
    transcript(AGENT_ENROLL, &[server_nonce, public_key, server_host.as_bytes(), &Sha256::digest(token.as_bytes())])
}

/// What the control plane signs for a desired state.
pub fn desired_state_message(encoded_state: &[u8]) -> Vec<u8> {
    transcript(DESIRED_STATE, &[encoded_state])
}

/// `sha256:<hex>` of a raw Ed25519 public key, as shown in the install command.
pub fn fingerprint(public_key: &[u8]) -> String {
    let mut out = String::from("sha256:");
    for byte in Sha256::digest(public_key) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_boundaries_are_unambiguous() {
        assert_ne!(agent_transcript(b"n", "ab", "c", 1), agent_transcript(b"n", "a", "bc", 1));
    }

    #[test]
    fn contexts_separate_the_signatures() {
        let a = agent_transcript(b"n", "id", "host", 1);
        let c = cp_transcript(b"n", b"n", "id", "host", 1);
        let d = desired_state_message(b"n");
        assert!(a != c && a != d && c != d);
    }

    #[test]
    fn fingerprint_is_hex_sha256() {
        let f = fingerprint(&[0u8; 32]);
        assert_eq!(f, "sha256:66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925");
    }
}
