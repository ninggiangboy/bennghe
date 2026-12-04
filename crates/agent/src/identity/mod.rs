// SPDX-License-Identifier: AGPL-3.0-only
//! The node's Ed25519 key. It lives in exactly one place: `identity.key`.
use std::{fs, os::unix::fs::PermissionsExt};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::SigningKey;

use crate::config::{Paths, write_private};

pub fn load(paths: &Paths) -> anyhow::Result<SigningKey> {
    let path = paths.identity();
    let mode = fs::metadata(&path).with_context(|| format!("reading {}", path.display()))?.permissions().mode();
    if mode & 0o077 != 0 {
        bail!("{} must not be readable by group or others (chmod 600)", path.display());
    }
    let text = fs::read_to_string(&path)?;
    let seed: [u8; 32] = STANDARD
        .decode(text.trim())
        .context("identity key is not valid base64")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("identity key must be 32 bytes"))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub fn load_or_create(paths: &Paths) -> anyhow::Result<SigningKey> {
    if !paths.identity().exists() {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("random source: {e}"))?;
        write_private(&paths.identity(), format!("{}\n", STANDARD.encode(seed)).as_bytes())?;
    }
    load(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_created_once_and_must_stay_private() {
        let paths = Paths::new(crate::testing::tempdir());
        let first = load_or_create(&paths).unwrap();
        assert_eq!(load_or_create(&paths).unwrap().to_bytes(), first.to_bytes());
        fs::set_permissions(paths.identity(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&paths).is_err());
    }
}
