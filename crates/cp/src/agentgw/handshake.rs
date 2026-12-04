// SPDX-License-Identifier: AGPL-3.0-only
//! Mutual authentication. The control plane proves itself first, so an agent never reveals a join
//! token or accepts instructions before it has checked the key it pinned.
use axum::extract::ws::WebSocket;
use bn_proto::{
    MAX_HANDSHAKE_FRAME_BYTES,
    agent::{AgentHello, Enroll, Enrolled, Reject, ServerChallenge, SupportLevel, Welcome, envelope::Payload},
    auth::{MAX_CLOCK_SKEW_SECS, NONCE_LEN, agent_transcript, cp_transcript, enroll_transcript},
};
use chrono::Utc;
use ed25519_dalek::{Signature, Signer, VerifyingKey};
use serde_json::json;
use uuid::Uuid;

use super::{
    authz::{Level, support_level},
    frames,
};
use crate::{
    app::AppState,
    audit::{self, Actor, Entry},
    enroll::{self, EnrollError},
    util::random_bytes,
};

pub struct Accepted {
    pub node_id: Uuid,
    pub cluster_id: Uuid,
    pub level: Level,
    pub hello: AgentHello,
    /// Sequence number of the last message sent, so the session continues counting.
    pub last_sent: u64,
}

pub enum Outcome {
    Session(Box<Accepted>),
    /// A new node was registered; it reconnects as a normal session.
    Enrolled,
}

#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    pub message: &'static str,
    cluster_id: Option<Uuid>,
    node_id: Option<Uuid>,
}

fn refuse(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message, cluster_id: None, node_id: None }
}

fn closed(_: frames::FrameError) -> Refusal {
    refuse("PROTOCOL", "the handshake was cut short or malformed")
}

fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "agent handshake failed internally");
    refuse("INTERNAL", "internal error")
}

fn verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = <[u8; 32]>::try_from(public_key).map_err(|_| ()).and_then(|k| VerifyingKey::from_bytes(&k).map_err(|_| ())) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(signature) else { return false };
    key.verify_strict(message, &signature).is_ok()
}

/// The names under which agents may reach this control plane. The signature of an agent covers
/// the host it dialled, so a server that relays our challenge to another agent gets nowhere.
fn expected_host(app: &AppState) -> Option<String> {
    app.config.public_domain.as_deref().map(str::to_ascii_lowercase)
}

/// Runs the handshake. On refusal the agent is told why and the attempt is audited.
pub async fn run(app: &AppState, socket: &mut WebSocket, ip: Option<&str>) -> Option<Outcome> {
    let mut sent = 0;
    match negotiate(app, socket, ip, &mut sent).await {
        Ok(outcome) => Some(outcome),
        Err(refusal) => {
            if let Some(ip) = ip {
                app.gateway.failures.record_failure(ip);
            }
            let actor = Actor { user_id: None, token_id: None, ip: ip.map(str::to_owned) };
            let scope = if refusal.cluster_id.is_some() { "cluster" } else { "global" };
            let mut entry = Entry::new("agent.connect", scope).scope_id(refusal.cluster_id).meta(json!({ "reason": refusal.code }));
            if let Some(node) = refusal.node_id {
                entry = entry.resource("node", node);
            }
            audit::record_denied(&app.pool, &actor, &entry, refusal.code).await;
            let reject = Payload::Reject(Reject { code: refusal.code.into(), message: refusal.message.into() });
            let _ = frames::send(socket, &mut sent, 0, reject).await;
            None
        }
    }
}

async fn negotiate(app: &AppState, socket: &mut WebSocket, ip: Option<&str>, sent: &mut u64) -> Result<Outcome, Refusal> {
    let envelope = frames::recv(socket, MAX_HANDSHAKE_FRAME_BYTES).await.map_err(closed)?;
    let hello_id = envelope.id;
    let Some(Payload::Hello(hello)) = envelope.payload else {
        return Err(refuse("PROTOCOL", "the first message must be a hello"));
    };
    if hello.agent_nonce.len() != NONCE_LEN {
        return Err(refuse("PROTOCOL", "the agent nonce has the wrong length"));
    }
    let host = expected_host(app).ok_or_else(|| refuse("NOT_CONFIGURED", "set BN_PUBLIC_DOMAIN on the control plane"))?;
    if hello.server_host.to_ascii_lowercase() != host {
        return Err(refuse("WRONG_HOST", "connect using the public domain of the control plane"));
    }
    let level = support_level(app.gateway.protocol_major, hello.protocol_major)
        .ok_or_else(|| refuse("AGENT_TOO_NEW", "the agent is newer than the control plane; upgrade the control plane first"))?;

    let server_nonce = random_bytes::<NONCE_LEN>();
    let signing = &app.identity.signing_key;
    let signature = signing
        .sign(&cp_transcript(&hello.agent_nonce, &server_nonce, &hello.agent_id, &hello.server_host, app.gateway.protocol_major))
        .to_bytes();
    let challenge = ServerChallenge {
        server_nonce: server_nonce.to_vec(),
        cp_public_key: signing.verifying_key().to_bytes().to_vec(),
        signature: signature.to_vec(),
        protocol_major: app.gateway.protocol_major,
        cp_instance_id: app.identity.instance_id.to_string(),
    };
    frames::send(socket, sent, hello_id, Payload::Challenge(challenge)).await.map_err(closed)?;

    let answer = frames::recv(socket, MAX_HANDSHAKE_FRAME_BYTES).await.map_err(closed)?;
    match answer.payload {
        Some(Payload::Enroll(request)) if hello.agent_id.is_empty() => {
            let enrolled = register(app, &hello, &server_nonce, &request, ip).await?;
            frames::send(socket, sent, answer.id, Payload::Enrolled(enrolled)).await.map_err(closed)?;
            Ok(Outcome::Enrolled)
        }
        Some(Payload::Auth(auth)) if !hello.agent_id.is_empty() => {
            let node_id: Uuid = hello.agent_id.parse().map_err(|_| refuse("UNKNOWN_NODE", "unknown node"))?;
            let node = sqlx::query!("select cluster_id, public_key, status from nodes where id = $1", node_id)
                .fetch_optional(&app.pool)
                .await
                .map_err(internal)?
                .ok_or_else(|| refuse("UNKNOWN_NODE", "unknown node"))?;
            let at = |code, message| Refusal { code, message, cluster_id: Some(node.cluster_id), node_id: Some(node_id) };
            let message = agent_transcript(&server_nonce, &hello.agent_id, &hello.server_host, auth.timestamp_unix);
            if !verify(&node.public_key, &message, &auth.signature) {
                return Err(at("BAD_SIGNATURE", "the signature does not match this node"));
            }
            if (Utc::now().timestamp() - auth.timestamp_unix).abs() > MAX_CLOCK_SKEW_SECS {
                return Err(at("CLOCK_SKEW", "the node clock differs from the control plane by more than five minutes"));
            }
            if node.status == "revoked" {
                return Err(at("REVOKED", "this node has been revoked"));
            }
            let welcome = Welcome {
                level: match level {
                    Level::Full => SupportLevel::Full as i32,
                    Level::UpdateOnly => SupportLevel::UpdateOnly as i32,
                },
                server_time_unix: Utc::now().timestamp(),
            };
            frames::send(socket, sent, answer.id, Payload::Welcome(welcome)).await.map_err(closed)?;
            Ok(Outcome::Session(Box::new(Accepted { node_id, cluster_id: node.cluster_id, level, hello, last_sent: *sent })))
        }
        _ => Err(refuse("PROTOCOL", "unexpected message in the handshake")),
    }
}

async fn register(
    app: &AppState,
    hello: &AgentHello,
    server_nonce: &[u8],
    request: &Enroll,
    ip: Option<&str>,
) -> Result<Enrolled, Refusal> {
    let message = enroll_transcript(server_nonce, &request.public_key, &hello.server_host, &request.token);
    if !verify(&request.public_key, &message, &request.signature) {
        return Err(refuse("BAD_SIGNATURE", "the signature does not match the offered key"));
    }
    let info = hello.node.clone().unwrap_or_default();
    let enrolled =
        enroll::enroll(&app.pool, app.identity.epoch, &request.token, &request.public_key, &info, ip).await.map_err(|e| match e {
            EnrollError::BadToken => refuse("BAD_TOKEN", "the join token is unknown, used or expired"),
            EnrollError::KeyInUse => refuse("KEY_IN_USE", "this key is already registered"),
            EnrollError::Database(e) => internal(e),
        })?;
    Ok(Enrolled { node_id: enrolled.node_id.to_string(), cluster_id: enrolled.cluster_id.to_string(), cluster_name: enrolled.cluster_name })
}
