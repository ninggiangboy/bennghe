// SPDX-License-Identifier: AGPL-3.0-only
//! Where the agent keeps its files, and what it learned at enrolment.
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_DATA_DIR: &str = "/var/lib/bennghe-agent";

#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
}

impl Paths {
    pub fn new(data: impl Into<PathBuf>) -> Self {
        Self { data: data.into() }
    }
    pub fn config(&self) -> PathBuf {
        self.data.join("agent.json")
    }
    /// The only copy of the node's private key.
    pub fn identity(&self) -> PathBuf {
        self.data.join("identity.key")
    }
    pub fn state(&self) -> PathBuf {
        self.data.join("state.db")
    }
    /// Files named by the desired state are written only below this directory.
    pub fn managed_files(&self) -> PathBuf {
        self.data.join("files")
    }
    pub fn bin_dir(&self) -> PathBuf {
        self.data.join("bin")
    }
    /// The WireGuard private key and the last applied peer list, so the interface can be rebuilt
    /// at boot without the control plane.
    pub fn wg_dir(&self) -> PathBuf {
        self.data.join("wg")
    }
    pub fn wg_private_key(&self) -> PathBuf {
        self.wg_dir().join("private.key")
    }
    pub fn wg_config(&self) -> PathBuf {
        self.wg_dir().join("config.json")
    }
    /// The firewall rules last applied, restored by the agent when the host reboots.
    pub fn firewall_dir(&self) -> PathBuf {
        self.data.join("firewall")
    }
    pub fn firewall_config(&self) -> PathBuf {
        self.firewall_dir().join("rules.json")
    }
    pub fn binary(&self) -> PathBuf {
        self.bin_dir().join("bennghe-agent")
    }
    pub fn previous_binary(&self) -> PathBuf {
        self.bin_dir().join("bennghe-agent.previous")
    }
    pub fn staged_binary(&self) -> PathBuf {
        self.bin_dir().join("bennghe-agent.new")
    }
    /// Present from the moment a new binary is installed until it has proved itself.
    pub fn update_pending(&self) -> PathBuf {
        self.data.join("update.pending")
    }
    /// Created by `preflight.sh` on the first start of a new binary.
    pub fn update_started(&self) -> PathBuf {
        self.data.join("update.started")
    }
    /// Left by `preflight.sh` after it restored the previous binary.
    pub fn update_failed(&self) -> PathBuf {
        self.data.join("update.failed")
    }
    /// Create this file by hand to let one older release be installed.
    pub fn allow_downgrade(&self) -> PathBuf {
        self.data.join("allow-downgrade")
    }

    pub fn ensure(&self) -> anyhow::Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.data).with_context(|| format!("creating {}", self.data.display()))
    }
}

/// Writes a file only the agent's user can read, replacing it atomically.
pub fn write_private(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let staged = path.with_extension("tmp");
    let _ = fs::remove_file(&staged);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .with_context(|| format!("creating {}", staged.display()))?;
    file.write_all(content)?;
    file.sync_all()?;
    fs::rename(&staged, path).with_context(|| format!("writing {}", path.display()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentConfig {
    pub server: String,
    /// `sha256:<hex>` of the control plane key, pinned at enrolment.
    pub cp_key: String,
    pub node_id: String,
    pub cluster_id: String,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

impl AgentConfig {
    pub fn load(paths: &Paths) -> anyhow::Result<Self> {
        let path = paths.config();
        let text = fs::read(&path).with_context(|| format!("reading {} (has this node enrolled?)", path.display()))?;
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        write_private(&paths.config(), &serde_json::to_vec_pretty(self)?)
    }
}

/// An address of a control plane or release server.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub tls: bool,
    /// Host name without port, as used for TLS.
    pub host: String,
    pub port: u16,
    /// Host, with the port only when it is not the default. The handshake signs this.
    pub authority: String,
    pub path: String,
}

impl Server {
    /// Accepts `https://` URLs, and plain `http://` only for this machine.
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let uri: hyper::Uri = url.parse().with_context(|| format!("`{url}` is not a URL"))?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => bail!("`{url}` must start with https://"),
        };
        let authority = uri.authority().with_context(|| format!("`{url}` has no host"))?;
        if authority.as_str().contains('@') {
            bail!("`{url}` must not contain credentials");
        }
        let host = authority.host().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        let default = if tls { 443 } else { 80 };
        let port = authority.port_u16().unwrap_or(default);
        let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !tls && !loopback {
            bail!("plain http:// is only allowed to this machine; use https://");
        }
        let shown = if host.contains(':') { format!("[{host}]") } else { host.clone() };
        let authority = if port == default { shown } else { format!("{shown}:{port}") };
        let path = uri.path_and_query().map_or_else(|| "/".into(), ToString::to_string);
        Ok(Self { tls, host, port, authority, path })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_are_normalised() {
        let s = Server::parse("https://CP.example.com:443").unwrap();
        assert_eq!((s.authority.as_str(), s.port, s.tls), ("cp.example.com", 443, true));
        assert_eq!(Server::parse("https://cp.example.com:8443").unwrap().authority, "cp.example.com:8443");
        assert_eq!(Server::parse("http://127.0.0.1:8080").unwrap().authority, "127.0.0.1:8080");
        assert_eq!(Server::parse("http://[::1]:9").unwrap().authority, "[::1]:9");
    }

    #[test]
    fn plain_http_is_refused_off_this_machine() {
        for url in ["http://cp.example.com", "http://10.0.0.5", "ftp://x", "cp.example.com", "https://u:p@x"] {
            assert!(Server::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::testing::tempdir();
        let path = dir.join("secret");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
