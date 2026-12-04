// SPDX-License-Identifier: AGPL-3.0-only
//! Protobuf envelopes over binary WebSocket frames.
use axum::extract::ws::{Message, WebSocket};
use bn_proto::agent::{Envelope, envelope::Payload};
use prost::Message as _;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("the connection closed")]
    Closed,
    #[error("the frame is too large")]
    TooLarge,
    #[error("the frame is not a protocol message")]
    Malformed,
}

pub async fn send(socket: &mut WebSocket, id: &mut u64, correlation_id: u64, payload: Payload) -> Result<(), FrameError> {
    *id += 1;
    let envelope = Envelope { id: *id, correlation_id, payload: Some(payload) };
    socket.send(Message::Binary(envelope.encode_to_vec().into())).await.map_err(|_| FrameError::Closed)
}

pub fn decode(bytes: &[u8], limit: usize) -> Result<Envelope, FrameError> {
    if bytes.len() > limit {
        return Err(FrameError::TooLarge);
    }
    Envelope::decode(bytes).map_err(|_| FrameError::Malformed)
}

/// Waits for the next protocol message, skipping WebSocket control frames.
pub async fn recv(socket: &mut WebSocket, limit: usize) -> Result<Envelope, FrameError> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Binary(bytes))) => return decode(&bytes, limit),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Text(_))) => return Err(FrameError::Malformed),
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(FrameError::Closed),
        }
    }
}
