// SPDX-License-Identifier: AGPL-3.0-only
//! Builds and signs the desired state of one node.
//!
//! The revision only moves forward and only when the content changes, so an agent can refuse
//! anything older than what it already applied. A new control plane epoch (restore from backup)
//! restarts that comparison and puts agents on hold until an admin confirms.
use bn_proto::{
    agent::{ClusterSpec, DesiredState, NodeSpec, SignedDesiredState},
    auth::desired_state_message,
};
use ed25519_dalek::Signer;
use prost::Message;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{app::AppState, secrets::Identity, util::sha256};

/// Returns `None` for unknown or revoked nodes: they get no instructions at all.
pub async fn build(pool: &PgPool, identity: &Identity, node_id: Uuid) -> Result<Option<SignedDesiredState>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The row lock keeps concurrent builds from handing out the same revision twice.
    let Some(node) = sqlx::query!(
        "select cluster_id, swarm_role, adopted_epoch, desired_revision, desired_hash from nodes
          where id = $1 and status <> 'revoked' for update",
        node_id
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };

    // Node files arrive with ingress (phase 4) and cluster resources with deploys (phase 5).
    // Workers get no cluster section at all, which tells them to leave Swarm resources alone.
    let mut state = DesiredState {
        node_id: node_id.to_string(),
        cluster_id: node.cluster_id.to_string(),
        cp_epoch: identity.epoch.to_string(),
        revision: 0,
        adoption_confirmed: node.adopted_epoch == identity.epoch,
        node: Some(NodeSpec::default()),
        cluster: (node.swarm_role == "manager").then(ClusterSpec::default),
    };
    let hash = sha256(&state.encode_to_vec());
    let mut revision = node.desired_revision;
    if node.desired_hash.as_deref() != Some(hash.as_slice()) {
        revision += 1;
        sqlx::query!("update nodes set desired_revision = $2, desired_hash = $3 where id = $1", node_id, revision, hash)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    state.revision = revision.unsigned_abs();
    Ok(Some(sign(identity, &state)))
}

pub fn sign(identity: &Identity, state: &DesiredState) -> SignedDesiredState {
    let encoded = state.encode_to_vec();
    let signature = identity.signing_key.sign(&desired_state_message(&encoded)).to_bytes().to_vec();
    SignedDesiredState { state: encoded, signature }
}

/// Sends the current desired state to a connected node. Does nothing when it is offline: it
/// receives the state on its next connection.
pub async fn push(app: &AppState, node_id: Uuid) -> Result<(), sqlx::Error> {
    if let Some(signed) = build(&app.pool, &app.identity, node_id).await? {
        app.gateway.sessions.send(node_id, bn_proto::agent::envelope::Payload::DesiredState(signed));
    }
    Ok(())
}
