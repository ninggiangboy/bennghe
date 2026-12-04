// SPDX-License-Identifier: AGPL-3.0-only
//! Replacing the agent's own binary safely.
//!
//! The release signature (minisign) is checked against the key built into the running agent, and
//! the version is read from the signed comment, so neither the control plane nor the download
//! server can install something unsigned or older. `preflight.sh`, run by systemd before every
//! start, puts the old binary back if the new one did not confirm itself.
mod download;

use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::Arc,
};

use anyhow::{Context, bail};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_private};

const MAX_BINARY_BYTES: u64 = 100 * 1024 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 4 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pending {
    pub job_id: String,
    pub from: String,
    pub to: String,
}

pub fn artifact_name() -> String {
    format!("bennghe-agent-{}-linux-musl", std::env::consts::ARCH)
}

pub struct Updater {
    paths: Paths,
    /// Release public key, or `None` in builds that were not given one.
    key: Option<String>,
    current: Version,
}

fn comment_field<'a>(comment: &'a str, name: &str) -> Option<&'a str> {
    comment.split_whitespace().find_map(|word| word.strip_prefix(name)?.strip_prefix(':'))
}

impl Updater {
    pub fn new(paths: Paths, key: Option<String>, current: &str) -> anyhow::Result<Self> {
        let current = Version::parse(current).with_context(|| format!("`{current}` is not a version"))?;
        Ok(Self { paths, key, current })
    }

    /// Checks a signed comment such as `bennghe-agent version:1.2.3 arch:x86_64` against what was
    /// asked for and what is running.
    fn check_release(&self, comment: &str, requested: &Version) -> anyhow::Result<()> {
        let version = comment_field(comment, "version").context("the signature does not name a version")?;
        let version = Version::parse(version).context("the signed version is malformed")?;
        let arch = comment_field(comment, "arch").context("the signature does not name an architecture")?;
        if arch != std::env::consts::ARCH {
            bail!("the release is built for {arch}");
        }
        if &version != requested {
            bail!("the signed release is {version}, not {requested}");
        }
        if version <= self.current && !self.paths.allow_downgrade().exists() {
            bail!("refusing to go from {} back to {version}", self.current);
        }
        Ok(())
    }

    /// Downloads the release next to the running binary and verifies it.
    pub async fn fetch(&self, base_url: &str, version: &str, tls: &Arc<rustls::ClientConfig>) -> anyhow::Result<()> {
        let key = self.key.as_deref().context("this build has no release key, so it cannot update itself")?;
        let key = PublicKey::from_base64(key).map_err(|e| anyhow::anyhow!("the built-in release key is invalid: {e}"))?;
        let requested = Version::parse(version).context("the requested version is malformed")?;
        let url = format!("{}/v{requested}/{}", base_url.trim_end_matches('/'), artifact_name());

        let mut text = Vec::new();
        download::download(&format!("{url}.minisig"), tls, MAX_SIGNATURE_BYTES, |chunk| {
            text.extend_from_slice(chunk);
            Ok(())
        })
        .await
        .context("downloading the signature")?;
        let signature = Signature::decode(std::str::from_utf8(&text).context("the signature is not text")?)
            .map_err(|e| anyhow::anyhow!("the signature is malformed: {e}"))?;
        // Reject a wrong or old release before downloading it. The comment is only trusted after
        // the signature over the binary has been verified, below.
        self.check_release(signature.trusted_comment(), &requested)?;

        fs::create_dir_all(self.paths.bin_dir())?;
        let staged = self.paths.staged_binary();
        let _ = fs::remove_file(&staged);
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&staged)?;
        let mut verifier = key.verify_stream(&signature).map_err(|e| anyhow::anyhow!("signature not accepted: {e}"))?;
        let result = download::download(&url, tls, MAX_BINARY_BYTES, |chunk| {
            verifier.update(chunk);
            file.write_all(chunk)
        })
        .await
        .context("downloading the release")
        .and_then(|()| verifier.finalize().map_err(|e| anyhow::anyhow!("the release signature does not verify: {e}")));
        if let Err(e) = result {
            let _ = fs::remove_file(&staged);
            return Err(e);
        }
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        file.sync_all()?;
        Ok(())
    }

    /// Puts the verified binary in place. The caller then exits so that systemd starts it.
    pub fn install(&self, job_id: &str, version: &str) -> anyhow::Result<()> {
        let current = self.paths.binary();
        if !current.exists() {
            bail!("{} does not exist; install the agent with install-agent.sh to enable updates", current.display());
        }
        let previous = self.paths.previous_binary();
        let _ = fs::remove_file(&previous);
        fs::hard_link(&current, &previous).context("keeping the current binary")?;
        let pending = Pending { job_id: job_id.into(), from: self.current.to_string(), to: version.into() };
        let _ = fs::remove_file(self.paths.update_started());
        write_private(&self.paths.update_pending(), &serde_json::to_vec(&pending)?)?;
        // Atomic: at every moment there is a complete binary at the path systemd starts.
        fs::rename(self.paths.staged_binary(), &current)?;
        let _ = fs::remove_file(self.paths.allow_downgrade());
        Ok(())
    }

    fn read(path: std::path::PathBuf) -> Option<Pending> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    pub fn pending(&self) -> Option<Pending> {
        Self::read(self.paths.update_pending())
    }

    /// The new binary works: forget the way back.
    pub fn confirm(&self) -> Option<Pending> {
        let pending = self.pending()?;
        let _ = fs::remove_file(self.paths.update_pending());
        let _ = fs::remove_file(self.paths.update_started());
        Some(pending)
    }

    /// An update that did not happen: rolled back by `preflight.sh`, or never swapped in.
    pub fn take_failed(&self) -> Option<Pending> {
        if let Some(failed) = Self::read(self.paths.update_failed()) {
            let _ = fs::remove_file(self.paths.update_failed());
            return Some(failed);
        }
        let pending = self.pending()?;
        if pending.to == self.current.to_string() {
            return None;
        }
        self.confirm()
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use super::*;
    use crate::testing::{FakeReleases, tempdir};

    const NEXT: &str = "9.9.9";

    fn installed() -> Paths {
        let paths = Paths::new(tempdir());
        fs::create_dir_all(paths.bin_dir()).unwrap();
        fs::write(paths.binary(), b"old binary").unwrap();
        paths
    }

    fn tls() -> Arc<rustls::ClientConfig> {
        crate::conn::tls::client_config(None).unwrap()
    }

    fn comment(version: &str) -> String {
        format!("bennghe-agent version:{version} arch:{}", std::env::consts::ARCH)
    }

    #[tokio::test]
    async fn a_signed_newer_release_is_installed_and_confirmed() {
        let releases = FakeReleases::start().await;
        releases.publish(NEXT, b"new binary", &comment(NEXT));
        let paths = installed();
        let updater = Updater::new(paths.clone(), Some(releases.public_key()), "1.0.0").unwrap();

        updater.fetch(&releases.base_url(), NEXT, &tls()).await.unwrap();
        updater.install("job", NEXT).unwrap();
        assert_eq!(fs::read(paths.binary()).unwrap(), b"new binary");
        assert_eq!(fs::read(paths.previous_binary()).unwrap(), b"old binary");

        let after = Updater::new(paths.clone(), None, NEXT).unwrap();
        assert!(after.take_failed().is_none(), "the new release is running");
        assert_eq!(after.confirm().unwrap().job_id, "job");
        assert!(after.pending().is_none());
    }

    #[tokio::test]
    async fn tampered_foreign_mislabelled_and_older_releases_are_refused() {
        let releases = FakeReleases::start().await;
        let paths = installed();
        let updater = Updater::new(paths.clone(), Some(releases.public_key()), "5.0.0").unwrap();
        let refused = async |version: &str| updater.fetch(&releases.base_url(), version, &tls()).await.unwrap_err().to_string();

        releases.publish("6.0.0", b"binary", &comment("6.0.0"));
        releases.tamper("6.0.0", b"binarz");
        assert!(refused("6.0.0").await.contains("does not verify"));
        assert!(!paths.staged_binary().exists(), "a rejected download is removed");

        // Validly signed, but an old release offered under a new number.
        releases.publish("7.0.0", b"old", &comment("4.0.0"));
        assert!(refused("7.0.0").await.contains("not 7.0.0"));

        releases.publish("4.0.0", b"old", &comment("4.0.0"));
        assert!(refused("4.0.0").await.contains("back to 4.0.0"));

        releases.publish("6.1.0", b"x", "bennghe-agent version:6.1.0 arch:mips");
        assert!(refused("6.1.0").await.contains("built for mips"));

        let other = FakeReleases::start().await;
        other.publish("6.2.0", b"x", &comment("6.2.0"));
        let error = updater.fetch(&other.base_url(), "6.2.0", &tls()).await.unwrap_err().to_string();
        assert!(error.contains("not accepted") || error.contains("verify"), "{error}");

        assert_eq!(fs::read(paths.binary()).unwrap(), b"old binary");
    }

    #[tokio::test]
    async fn a_local_flag_allows_one_downgrade() {
        let releases = FakeReleases::start().await;
        releases.publish("4.0.0", b"older", &comment("4.0.0"));
        let paths = installed();
        fs::write(paths.allow_downgrade(), b"").unwrap();
        let updater = Updater::new(paths.clone(), Some(releases.public_key()), "5.0.0").unwrap();
        updater.fetch(&releases.base_url(), "4.0.0", &tls()).await.unwrap();
        updater.install("job", "4.0.0").unwrap();
        assert!(!paths.allow_downgrade().exists(), "the override is used up");
    }

    #[tokio::test]
    async fn a_build_without_a_release_key_never_updates() {
        let updater = Updater::new(installed(), None, "1.0.0").unwrap();
        assert!(updater.fetch("http://127.0.0.1:1", NEXT, &tls()).await.unwrap_err().to_string().contains("no release key"));
    }

    fn preflight(data: &Path) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/agent/preflight.sh");
        assert!(Command::new("sh").arg(script).arg(data).status().unwrap().success());
    }

    #[test]
    fn preflight_restores_the_old_binary_on_the_second_unconfirmed_start() {
        let paths = installed();
        let updater = Updater::new(paths.clone(), None, "1.0.0").unwrap();
        fs::write(paths.staged_binary(), b"broken binary").unwrap();
        updater.install("job", NEXT).unwrap();

        preflight(&paths.data);
        assert_eq!(fs::read(paths.binary()).unwrap(), b"broken binary", "the new binary gets one chance");
        preflight(&paths.data);
        assert_eq!(fs::read(paths.binary()).unwrap(), b"old binary");
        assert_eq!(updater.take_failed().unwrap().job_id, "job");
        assert!(updater.take_failed().is_none() && updater.pending().is_none());
    }

    #[test]
    fn preflight_leaves_a_healthy_install_alone() {
        let paths = installed();
        preflight(&paths.data);
        preflight(&paths.data);
        assert_eq!(fs::read(paths.binary()).unwrap(), b"old binary");
    }

    #[test]
    fn preflight_recovers_a_missing_binary() {
        let paths = installed();
        fs::rename(paths.binary(), paths.previous_binary()).unwrap();
        preflight(&paths.data);
        assert_eq!(fs::read(paths.binary()).unwrap(), b"old binary");
    }
}
