// SPDX-License-Identifier: AGPL-3.0-only
//! The connection to the control plane: dialling, mutual authentication and framing. The agent
//! only ever dials out.
pub mod tls;

use std::{sync::Arc, time::Duration};

use bn_proto::{
    AGENT_PATH, MAX_FRAME_BYTES,
    agent::{AgentHello, Envelope, Reject, ServerChallenge, envelope::Payload},
    auth::{NONCE_LEN, cp_transcript, fingerprint},
};
use ed25519_dalek::{Signature, VerifyingKey};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::config::Server;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("the control plane refused the connection: {code} ({message})")]
    Rejected { code: String, message: String },
    /// Never sent anything secret: this check happens before any credential leaves the node.
    #[error("the server is not the control plane this node trusts")]
    WrongControlPlane,
    #[error("{0}")]
    Transport(String),
}

fn transport(e: impl std::fmt::Display) -> ConnectionError {
    ConnectionError::Transport(e.to_string())
}

pub struct Socket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    sent: u64,
}

pub enum Incoming {
    Message(Box<Envelope>),
    /// A ping or pong: proof that the peer is alive.
    Alive,
}

impl Socket {
    pub async fn open(server: &Server, tls: Arc<rustls::ClientConfig>) -> Result<Self, ConnectionError> {
        let scheme = if server.tls { "wss" } else { "ws" };
        let url = format!("{scheme}://{}{AGENT_PATH}", server.authority);
        let mut config = WebSocketConfig::default();
        // The defaults reserve far more than an idle agent needs.
        config.read_buffer_size = 16 * 1024;
        config.write_buffer_size = 16 * 1024;
        config.max_message_size = Some(MAX_FRAME_BYTES);
        config.max_frame_size = Some(MAX_FRAME_BYTES);
        let connect = connect_async_tls_with_config(url, Some(config), false, Some(Connector::Rustls(tls)));
        let (stream, _) =
            tokio::time::timeout(CONNECT_TIMEOUT, connect).await.map_err(|_| transport("connecting timed out"))?.map_err(transport)?;
        Ok(Self { stream, sent: 0 })
    }

    pub async fn send(&mut self, payload: Payload) -> Result<(), ConnectionError> {
        self.sent += 1;
        let envelope = Envelope { id: self.sent, correlation_id: 0, payload: Some(payload) };
        let write = self.stream.send(Message::Binary(envelope.encode_to_vec().into()));
        tokio::time::timeout(CONNECT_TIMEOUT, write).await.map_err(|_| transport("sending timed out"))?.map_err(transport)
    }

    pub async fn ping(&mut self) -> Result<(), ConnectionError> {
        self.stream.send(Message::Ping(Default::default())).await.map_err(transport)
    }

    /// Cancel safe, so it can be one branch of a `select!`.
    pub async fn next(&mut self) -> Result<Incoming, ConnectionError> {
        match self.stream.next().await {
            Some(Ok(Message::Binary(bytes))) => Envelope::decode(bytes.as_ref()).map(|e| Incoming::Message(Box::new(e))).map_err(transport),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => Ok(Incoming::Alive),
            Some(Ok(Message::Close(_))) | None => Err(transport("the control plane closed the connection")),
            Some(Ok(_)) => Err(transport("unexpected frame")),
            Some(Err(e)) => Err(transport(e)),
        }
    }

    /// The next protocol message during the handshake. A refusal becomes an error.
    pub async fn expect(&mut self) -> Result<Payload, ConnectionError> {
        let wait = async {
            loop {
                if let Incoming::Message(envelope) = self.next().await? {
                    match envelope.payload {
                        Some(Payload::Reject(Reject { code, message })) => return Err(ConnectionError::Rejected { code, message }),
                        Some(payload) => return Ok(payload),
                        None => {}
                    }
                }
            }
        };
        tokio::time::timeout(CONNECT_TIMEOUT, wait).await.map_err(|_| transport("the handshake timed out"))?
    }
}

pub struct Verified {
    pub challenge: ServerChallenge,
    pub cp_key: VerifyingKey,
}

/// Sends the hello and checks that the answer comes from the pinned control plane key.
pub async fn authenticate_server(socket: &mut Socket, hello: AgentHello, pinned: &str) -> Result<Verified, ConnectionError> {
    let (nonce, agent_id, server_host) = (hello.agent_nonce.clone(), hello.agent_id.clone(), hello.server_host.clone());
    socket.send(Payload::Hello(hello)).await?;
    let Payload::Challenge(challenge) = socket.expect().await? else {
        return Err(transport("expected a challenge"));
    };
    if !fingerprint(&challenge.cp_public_key).eq_ignore_ascii_case(pinned) || challenge.server_nonce.len() != NONCE_LEN {
        return Err(ConnectionError::WrongControlPlane);
    }
    let cp_key = <[u8; 32]>::try_from(challenge.cp_public_key.as_slice())
        .ok()
        .and_then(|k| VerifyingKey::from_bytes(&k).ok())
        .ok_or(ConnectionError::WrongControlPlane)?;
    let signature = Signature::from_slice(&challenge.signature).map_err(|_| ConnectionError::WrongControlPlane)?;
    let message = cp_transcript(&nonce, &challenge.server_nonce, &agent_id, &server_host, challenge.protocol_major);
    cp_key.verify_strict(&message, &signature).map_err(|_| ConnectionError::WrongControlPlane)?;
    Ok(Verified { challenge, cp_key })
}

/// Exponential backoff with jitter, capped at one minute.
#[derive(Default)]
pub struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub const MAX: Duration = Duration::from_secs(60);

    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn delay(&mut self) -> Duration {
        let base = Duration::from_secs(1 << self.attempt.min(6)).min(Self::MAX);
        self.attempt = self.attempt.saturating_add(1);
        // Between half and all of the base, so a fleet does not reconnect in one wave.
        let mut random = [0u8; 2];
        let _ = getrandom::fill(&mut random);
        base.mul_f64(0.5 + f64::from(u16::from_le_bytes(random)) / f64::from(u16::MAX) / 2.0)
    }
}

pub fn nonce() -> anyhow::Result<[u8; NONCE_LEN]> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("random source: {e}"))?;
    Ok(nonce)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_at_most_a_minute() {
        let mut backoff = Backoff::default();
        let delays: Vec<Duration> = (0..20).map(|_| backoff.delay()).collect();
        assert!(delays[0] <= Duration::from_secs(1) && delays[0] >= Duration::from_millis(500));
        assert!(delays.iter().all(|d| *d <= Backoff::MAX));
        assert!(delays[19] >= Duration::from_secs(30));
    }
}
