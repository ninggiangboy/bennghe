// SPDX-License-Identifier: AGPL-3.0-only
//! Registering a new node with a one-time join token.
use std::path::PathBuf;

use anyhow::{Context, bail};
use bn_proto::{
    agent::{AgentHello, Enroll, envelope::Payload},
    auth::enroll_transcript,
};
use ed25519_dalek::Signer;

use crate::{
    config::{AgentConfig, Paths, Server},
    conn::{self, Socket},
    dockerx::Engine,
    identity,
    runtime::{Options, node_info},
};

/// Connects, checks the control plane against the pinned fingerprint, and only then hands over the
/// token together with a freshly generated key.
pub async fn enroll<E: Engine>(
    paths: &Paths,
    engine: &E,
    options: &Options,
    server_url: &str,
    cp_key: &str,
    token: &str,
    ca_file: Option<PathBuf>,
) -> anyhow::Result<AgentConfig> {
    paths.ensure()?;
    if paths.config().exists() {
        bail!("this node is already enrolled ({}); remove that file to enrol again", paths.config().display());
    }
    if !cp_key.starts_with("sha256:") || cp_key.len() != "sha256:".len() + 64 {
        bail!("--cp-key must look like sha256:<64 hex characters>");
    }
    let server = Server::parse(server_url)?;
    let key = identity::load_or_create(paths)?;
    let public_key = key.verifying_key().to_bytes().to_vec();

    let node = node_info(engine, paths).await;
    let mut socket = Socket::open(&server, conn::tls::client_config(ca_file.as_deref())?).await?;
    let hello = AgentHello {
        agent_id: String::new(),
        agent_version: options.version.clone(),
        protocol_major: options.protocol_major,
        protocol_minor: bn_proto::PROTOCOL_VERSION.minor,
        agent_nonce: conn::nonce()?.to_vec(),
        server_host: server.authority.clone(),
        node: Some(node),
        applied: None,
    };
    let verified = conn::authenticate_server(&mut socket, hello, cp_key).await?;
    let signature = key.sign(&enroll_transcript(&verified.challenge.server_nonce, &public_key, &server.authority, token));
    socket.send(Payload::Enroll(Enroll { token: token.into(), public_key, signature: signature.to_bytes().to_vec() })).await?;
    let Payload::Enrolled(enrolled) = socket.expect().await.context("enrolling")? else {
        bail!("the control plane did not confirm the enrolment");
    };

    let config = AgentConfig {
        server: server_url.trim_end_matches('/').to_owned(),
        cp_key: cp_key.to_ascii_lowercase(),
        node_id: enrolled.node_id,
        cluster_id: enrolled.cluster_id,
        ca_file,
    };
    config.save(paths)?;
    tracing::info!(cluster = %enrolled.cluster_name, node_id = %config.node_id, "enrolled");
    Ok(config)
}
