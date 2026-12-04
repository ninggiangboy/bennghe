// SPDX-License-Identifier: AGPL-3.0-only
//! The agent gateway: the WebSocket endpoint every node connects to.
pub mod authz;
mod frames;
mod handshake;
mod inbound;
pub mod registry;

use std::{net::IpAddr, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use bn_proto::{
    IDLE_TIMEOUT_SECS, MAX_AGENT_FRAME_BYTES, PING_INTERVAL_SECS,
    agent::{Ack, envelope::Payload},
};
use serde_json::json;
use tokio::{sync::Semaphore, time::Instant};

use crate::{
    app::AppState,
    auth::ratelimit::RateLimiter,
    cluster::rollout,
    desired,
    events::{self, Event, kind},
    node,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections that have not authenticated yet are limited, so strangers cannot hold many open.
const MAX_PENDING: usize = 128;

pub struct Gateway {
    pub protocol_major: u32,
    pub sessions: registry::Registry,
    /// Failed handshakes per source address.
    pub failures: RateLimiter,
    pub pending: Semaphore,
}

impl Gateway {
    pub fn new(protocol_major: u32) -> Self {
        Self {
            protocol_major,
            sessions: registry::Registry::default(),
            failures: RateLimiter::new(30, Duration::from_secs(60)),
            pending: Semaphore::new(MAX_PENDING),
        }
    }
}

/// Drives one agent connection from handshake to close.
pub async fn serve(app: AppState, mut socket: WebSocket, ip: Option<IpAddr>) {
    let ip = ip.map(|i| i.to_string());
    let outcome = {
        let Ok(_permit) = app.gateway.pending.try_acquire() else { return };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake::run(&app, &mut socket, ip.as_deref())).await
    };
    let Ok(Some(handshake::Outcome::Session(accepted))) = outcome else { return };
    if let Err(e) = session(&app, socket, *accepted, ip).await {
        tracing::warn!(error = %e, "agent session ended with an error");
    }
}

async fn session(app: &AppState, mut socket: WebSocket, accepted: handshake::Accepted, ip: Option<String>) -> Result<(), sqlx::Error> {
    let node_id = accepted.node_id;
    let info = accepted.hello.node.clone().unwrap_or_default();
    node::connected(&app.pool, node_id, &accepted.hello.agent_version, accepted.hello.protocol_major, &info, ip.as_deref()).await?;

    let mut registered = app.gateway.sessions.register(node_id);
    // A revocation between the handshake and the registration would have found no session to
    // close, so look again now that there is one.
    let live = sqlx::query_scalar!(r#"select exists(select 1 from nodes where id = $1 and status <> 'revoked') as "e!""#, node_id)
        .fetch_one(&app.pool)
        .await?;
    if !live {
        app.gateway.sessions.unregister(node_id, registered.session);
        return Ok(());
    }
    if registered.started_flapping {
        let mut tx = app.pool.begin().await?;
        events::emit(
            &mut tx,
            Event {
                kind: kind::NODE_SESSION_FLAPPING,
                project_id: None,
                data: json!({ "cluster_id": accepted.cluster_id, "node_id": node_id }),
            },
        )
        .await?;
        tx.commit().await?;
    }
    tracing::info!(%node_id, version = %accepted.hello.agent_version, level = ?accepted.level, "agent connected");

    let mut peer = inbound::Peer { node_id, cluster_id: accepted.cluster_id, level: accepted.level, ip, denials: 0 };
    match accepted.level {
        authz::Level::Full => {
            let applied = accepted.hello.applied.clone().unwrap_or_default();
            node::report_applied(&app.pool, node_id, app.identity.epoch, &applied).await?;
            desired::push(app, node_id).await?;
        }
        authz::Level::UpdateOnly => {
            rollout::queue_for_outdated(app, node_id, accepted.cluster_id, &app.config.agent_version).await?;
        }
    }
    rollout::dispatch(app, node_id).await?;

    let mut sent = accepted.last_sent;
    let mut ping = tokio::time::interval(Duration::from_secs(PING_INTERVAL_SECS));
    let idle = Duration::from_secs(IDLE_TIMEOUT_SECS);
    let mut deadline = Instant::now() + idle;
    let result = loop {
        tokio::select! {
            frame = socket.recv() => {
                deadline = Instant::now() + idle;
                match frame {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Ok(envelope) = frames::decode(&bytes, MAX_AGENT_FRAME_BYTES) else { break Ok(()) };
                        let Some(payload) = envelope.payload else { continue };
                        match inbound::handle(app, &mut peer, payload).await {
                            Ok(ids) if ids.is_empty() => {}
                            Ok(item_ids) => {
                                let ack = Payload::Ack(Ack { item_ids });
                                if frames::send(&mut socket, &mut sent, envelope.id, ack).await.is_err() { break Ok(()) }
                            }
                            // Dropping the session makes the agent resend what was not acknowledged.
                            Err(e) => break Err(e),
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => break Ok(()),
                }
            }
            outgoing = registered.rx.recv() => {
                // `None` means a newer session took over or the node was revoked.
                let Some(payload) = outgoing else { break Ok(()) };
                if frames::send(&mut socket, &mut sent, 0, payload).await.is_err() { break Ok(()) }
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() { break Ok(()) }
            }
            _ = tokio::time::sleep_until(deadline) => break Ok(()),
        }
    };
    app.gateway.sessions.unregister(node_id, registered.session);
    tracing::info!(%node_id, "agent disconnected");
    result
}
