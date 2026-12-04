// SPDX-License-Identifier: AGPL-3.0-only
//! The WebSocket agents connect to. It is part of the API document so that, like every route, it
//! declares its permission; authentication happens inside the protocol.
use axum::{
    Extension,
    extract::{State, ws::WebSocketUpgrade},
    response::{IntoResponse, Response},
};
use bn_proto::MAX_AGENT_FRAME_BYTES;

use crate::{
    agentgw,
    app::AppState,
    error::{ApiError, ErrorBody},
    httpserver::context::ClientIp,
};

#[utoipa::path(
    operation_id = "agent_connect",
    get,
    path = "/api/agent/v1/connect",
    tag = "agent",
    responses(
        (status = 101, description = "WebSocket carrying protobuf `bn.agent.v1.Envelope` messages"),
        (status = 429, body = ErrorBody),
    ),
    extensions(("x-permission" = json!({"action": "agent.connect", "scope": "public"}))),
)]
pub async fn connect(State(app): State<AppState>, Extension(ip): Extension<ClientIp>, upgrade: WebSocketUpgrade) -> Response {
    if let Some(ip) = ip.0
        && app.gateway.failures.is_blocked(&ip.to_string())
    {
        return ApiError::too_many_requests().into_response();
    }
    upgrade
        .max_message_size(MAX_AGENT_FRAME_BYTES)
        .max_frame_size(MAX_AGENT_FRAME_BYTES)
        .on_upgrade(move |socket| agentgw::serve(app, socket, ip.0))
}
