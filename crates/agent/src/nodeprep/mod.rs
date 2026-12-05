// SPDX-License-Identifier: AGPL-3.0-only
//! The readiness gate (`bn.ready`) and the node files Docker needs before it can join Swarm.
//!
//! A node only receives workloads once everything below holds. Missing one condition removes the
//! label again, so no service is scheduled onto a node whose overlay address or firewall is not
//! in place.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use bn_proto::agent::NodeSpec;

use crate::{config::Paths, firewall, wg};

pub const WG_UNIT: &str = "/etc/systemd/system/bn-wg-up.service";
pub const DOCKER_DROPIN: &str = "/etc/systemd/system/docker.service.d/10-bn-wg.conf";
pub const DAEMON_JSON: &str = "/etc/docker/daemon.json";
pub const HOSTS: &str = "/etc/hosts";
pub const CERTS_DIR: &str = "/etc/docker/certs.d";

/// Where the boot unit starts the agent to rebuild the interface.
pub const AGENT_BINARY: &str = "/var/lib/bennghe-agent/bin/bennghe-agent";

/// The system paths the preparation writes to. Tests replace them with a temporary directory.
#[derive(Debug, Clone)]
pub struct SystemPaths {
    pub wg_unit: PathBuf,
    pub docker_dropin: PathBuf,
    pub daemon_json: PathBuf,
    pub hosts: PathBuf,
    pub certs_dir: PathBuf,
    /// Set by tests to skip `systemctl` and Docker restarts.
    pub run_system_commands: bool,
}

impl Default for SystemPaths {
    fn default() -> Self {
        Self {
            wg_unit: WG_UNIT.into(),
            docker_dropin: DOCKER_DROPIN.into(),
            daemon_json: DAEMON_JSON.into(),
            hosts: HOSTS.into(),
            certs_dir: CERTS_DIR.into(),
            run_system_commands: true,
        }
    }
}

impl SystemPaths {
    /// A copy rooted at `root`, for tests.
    pub fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            wg_unit: root.join("systemd/bn-wg-up.service"),
            docker_dropin: root.join("systemd/docker.service.d/10-bn-wg.conf"),
            daemon_json: root.join("docker/daemon.json"),
            hosts: root.join("hosts"),
            certs_dir: root.join("docker/certs.d"),
            run_system_commands: false,
        }
    }
}

/// A file the agent places outside its data directory, with the exact content and mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub path: PathBuf,
    pub content: Vec<u8>,
    pub mode: u32,
}

pub fn wg_unit() -> Unit {
    let content = format!(
        "[Unit]\n\
         Description=Bennghe WireGuard mesh interface\n\
         Documentation=https://github.com/ninggiangboy/bennghe\n\
         # A node has to come back on its own, however long the trouble lasts.\n\
         StartLimitIntervalSec=0\n\
         Before=docker.service\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         # Rebuilds bn-wg0 from the local cache; no control plane is involved.\n\
         ExecStart={AGENT_BINARY} wg-up\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    );
    Unit { path: WG_UNIT.into(), content: content.into_bytes(), mode: 0o644 }
}

pub fn docker_dropin() -> Unit {
    let content = "[Unit]\n\
                   # dockerd must never start before the overlay address exists, or Swarm would\n\
                   # advertise an address the node does not have yet.\n\
                   After=bn-wg-up.service\n\
                   Requires=bn-wg-up.service\n"
        .to_owned();
    Unit { path: DOCKER_DROPIN.into(), content: content.into_bytes(), mode: 0o644 }
}

/// `daemon.json` with the keys the platform owns. Other keys already present are preserved, and a
/// conflicting value for one of ours is an error rather than a silent overwrite.
pub fn daemon_json(path: &Path, mtu: u32) -> anyhow::Result<Vec<u8>> {
    let current: serde_json::Value = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("{} is not valid JSON", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut object = match current {
        serde_json::Value::Object(map) => map,
        _ => bail!("{} is not a JSON object", path.display()),
    };
    let mut network_opts = match object.remove("default-network-opts") {
        Some(serde_json::Value::Object(map)) => map,
        Some(serde_json::Value::Null) | None => serde_json::Map::new(),
        Some(_) => bail!("`default-network-opts` in {} is not an object", path.display()),
    };
    let mut overlay = match network_opts.remove("overlay") {
        Some(serde_json::Value::Object(map)) => map,
        Some(serde_json::Value::Null) | None => serde_json::Map::new(),
        Some(_) => bail!("`default-network-opts.overlay` in {} is not an object", path.display()),
    };
    let wanted = mtu.to_string();
    if let Some(existing) = overlay.get("com.docker.network.driver.mtu").and_then(|v| v.as_str())
        && existing != wanted
    {
        bail!("{} already sets the overlay MTU to {existing}; the cluster MTU is {mtu}", path.display());
    }
    overlay.insert("com.docker.network.driver.mtu".into(), serde_json::Value::String(wanted));
    network_opts.insert("overlay".into(), serde_json::Value::Object(overlay));
    object.insert("default-network-opts".into(), serde_json::Value::Object(network_opts));
    Ok(serde_json::to_vec_pretty(&serde_json::Value::Object(object))?)
}

/// Writes `unit` when its content or mode differ, so a repeat costs nothing.
fn install(unit: &Unit) -> anyhow::Result<bool> {
    let unchanged = fs::read(&unit.path).is_ok_and(|current| current == unit.content)
        && fs::metadata(&unit.path).is_ok_and(|m| m.permissions().mode() & 0o777 == unit.mode);
    if unchanged {
        return Ok(false);
    }
    if let Some(parent) = unit.path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let staged = unit.path.with_extension("bn-new");
    let _ = fs::remove_file(&staged);
    fs::write(&staged, &unit.content).with_context(|| format!("writing {}", staged.display()))?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(unit.mode))?;
    fs::rename(&staged, &unit.path).with_context(|| format!("installing {}", unit.path.display()))?;
    Ok(true)
}

fn systemctl(args: &[&str]) -> anyhow::Result<()> {
    let status =
        std::process::Command::new("systemctl").args(args).status().with_context(|| format!("running systemctl {}", args.join(" ")))?;
    if !status.success() {
        bail!("systemctl {} failed", args.join(" "));
    }
    Ok(())
}

/// What preparing the node changed, so the reconciler can report it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prep {
    pub changed: usize,
    pub errors: Vec<String>,
}

/// Places the boot unit, the Docker drop-in, the daemon settings and the registry files. Runs on
/// every pass and only restarts Docker when its configuration actually changed.
pub fn prepare(paths: &Paths, system: &SystemPaths, spec: &NodeSpec) -> Prep {
    let mut prep = Prep::default();
    let Some(wg_spec) = &spec.wireguard else {
        return prep;
    };
    let mtu = u32::try_from(wg_spec.mtu).unwrap_or(1420);
    let mut reload = false;
    for mut unit in [wg_unit(), docker_dropin()] {
        unit.path = if unit.path == Path::new(WG_UNIT) { system.wg_unit.clone() } else { system.docker_dropin.clone() };
        match install(&unit) {
            Ok(true) => {
                prep.changed += 1;
                reload = true;
            }
            Ok(false) => {}
            Err(e) => prep.errors.push(format!("{e:#}")),
        }
    }
    if reload
        && system.run_system_commands
        && let Err(e) = systemctl(&["daemon-reload"])
    {
        prep.errors.push(format!("{e:#}"));
    }
    match daemon_json(&system.daemon_json, mtu) {
        Ok(wanted) if fs::read(&system.daemon_json).map(|c| c != wanted).unwrap_or(true) => {
            let unit = Unit { path: system.daemon_json.clone(), content: wanted, mode: 0o644 };
            match install(&unit) {
                Ok(_) => {
                    prep.changed += 1;
                    if system.run_system_commands
                        && let Err(e) = systemctl(&["restart", "docker"])
                    {
                        prep.errors.push(format!("{e:#}"));
                    }
                }
                Err(e) => prep.errors.push(format!("{e:#}")),
            }
        }
        Ok(_) => {}
        Err(e) => prep.errors.push(format!("{e:#}")),
    }
    if let Some(result) = registry_files(system, spec) {
        match result {
            Ok(true) => prep.changed += 1,
            Ok(false) => {}
            Err(e) => prep.errors.push(format!("{e:#}")),
        }
    }
    let _ = paths;
    prep
}

/// `/etc/hosts` and the registry CA, once a registry host is part of the spec.
fn registry_files(system: &SystemPaths, spec: &NodeSpec) -> Option<anyhow::Result<bool>> {
    let host = spec.registry_host.trim();
    if host.is_empty() {
        return None;
    }
    Some((|| {
        let mut changed = false;
        if !hosts_has(&system.hosts, host)? {
            let address = spec.wireguard.as_ref().map(|wg| wg.address.clone()).unwrap_or_default();
            append_hosts(&system.hosts, host, &address)?;
            changed = true;
        }
        if !spec.registry_ca.is_empty() {
            let dir = system.certs_dir.join(format!("{host}:5000"));
            let path = dir.join("ca.crt");
            if fs::read(&path).ok().as_deref() != Some(spec.registry_ca.as_slice()) {
                fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
                fs::write(&path, &spec.registry_ca).with_context(|| format!("writing {}", path.display()))?;
                changed = true;
            }
        }
        Ok(changed)
    })())
}

fn hosts_has(path: &Path, host: &str) -> anyhow::Result<bool> {
    let text = fs::read_to_string(path).unwrap_or_default();
    Ok(text.lines().any(|line| line.split_whitespace().skip(1).any(|name| name == host)))
}

fn append_hosts(path: &Path, host: &str, address: &str) -> anyhow::Result<()> {
    let ip = address.split('/').next().unwrap_or("");
    let mut text = fs::read_to_string(path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("{ip}\t{host}\n"));
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// The conditions for `bn.ready`. Returns one line per unmet condition.
pub fn unmet(spec: &NodeSpec, status: &wg::Status, backend: Option<&str>, firewall_applied: bool) -> Vec<String> {
    let mut problems = Vec::new();
    match &spec.wireguard {
        None => problems.push("the control plane has not allocated an address yet".to_owned()),
        Some(_) if !status.up => problems.push("the WireGuard interface is down".to_owned()),
        Some(_) => {
            if status.peers_configured > 0 && status.peers_connected == 0 {
                problems.push("no WireGuard peer has completed a handshake yet".to_owned());
            }
        }
    }
    if !firewall::backend_supported(backend) {
        problems.push(format!("Docker's firewall backend is {}, but only iptables is supported", backend.unwrap_or("unknown")));
    }
    if !firewall_applied {
        problems.push("the firewall rules have not been applied".to_owned());
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> NodeSpec {
        NodeSpec {
            wireguard: Some(bn_proto::agent::WireguardSpec { address: "10.77.0.2/24".into(), mtu: 1420, ..Default::default() }),
            ..Default::default()
        }
    }

    fn root() -> SystemPaths {
        SystemPaths::under(crate::testing::tempdir())
    }

    #[test]
    fn the_boot_unit_keeps_docker_behind_the_interface() {
        let text = String::from_utf8(wg_unit().content).unwrap();
        assert!(text.contains("Before=docker.service"));
        assert!(text.contains("ExecStart=/var/lib/bennghe-agent/bin/bennghe-agent wg-up"));
        assert!(text.contains("RemainAfterExit=yes"));
        let dropin = String::from_utf8(docker_dropin().content).unwrap();
        assert!(dropin.contains("After=bn-wg-up.service") && dropin.contains("Requires=bn-wg-up.service"));
    }

    #[test]
    fn daemon_json_keeps_other_keys_and_refuses_a_conflicting_mtu() {
        let dir = crate::testing::tempdir();
        let path = dir.join("daemon.json");
        fs::write(&path, br#"{"log-driver":"json-file","default-network-opts":{"bridge":{"x":"1"}}}"#).unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&daemon_json(&path, 1420).unwrap()).unwrap();
        assert_eq!(updated["log-driver"], "json-file");
        assert_eq!(updated["default-network-opts"]["bridge"]["x"], "1");
        assert_eq!(updated["default-network-opts"]["overlay"]["com.docker.network.driver.mtu"], "1420");

        fs::write(&path, br#"{"default-network-opts":{"overlay":{"com.docker.network.driver.mtu":"1500"}}}"#).unwrap();
        let error = daemon_json(&path, 1420).unwrap_err().to_string();
        assert!(error.contains("already sets the overlay MTU to 1500"), "{error}");
    }

    #[test]
    fn preparing_writes_the_units_and_the_mtu_once() {
        let paths = Paths::new(crate::testing::tempdir());
        let system = root();
        let spec = spec();
        assert_eq!(prepare(&paths, &system, &spec).changed, 3, "{:?}", prepare(&paths, &system, &spec));
        assert_eq!(prepare(&paths, &system, &spec), Prep::default(), "a second pass changes nothing");
        assert!(system.wg_unit.exists() && system.docker_dropin.exists());
        let daemon: serde_json::Value = serde_json::from_slice(&fs::read(&system.daemon_json).unwrap()).unwrap();
        assert_eq!(daemon["default-network-opts"]["overlay"]["com.docker.network.driver.mtu"], "1420");
    }

    #[test]
    fn a_registry_host_goes_into_hosts_and_its_ca_into_certs_d() {
        let paths = Paths::new(crate::testing::tempdir());
        let system = root();
        let spec = NodeSpec {
            wireguard: Some(bn_proto::agent::WireguardSpec { address: "10.77.0.2/24".into(), mtu: 1420, ..Default::default() }),
            registry_host: "registry.prod.bn.internal".into(),
            registry_ca: b"PEM".to_vec(),
            ..Default::default()
        };
        assert_eq!(prepare(&paths, &system, &spec).changed, 4);
        let hosts = fs::read_to_string(&system.hosts).unwrap();
        assert!(hosts.contains("10.77.0.2\tregistry.prod.bn.internal"));
        assert_eq!(fs::read(system.certs_dir.join("registry.prod.bn.internal:5000/ca.crt")).unwrap(), b"PEM");
        assert_eq!(prepare(&paths, &system, &spec), Prep::default(), "a second pass changes nothing");
    }

    #[test]
    fn readiness_needs_an_address_a_live_interface_iptables_and_rules() {
        let spec = spec();
        let up = wg::Status { up: true, peers_configured: 1, peers_connected: 1, ..Default::default() };
        assert!(unmet(&spec, &up, Some("iptables"), true).is_empty(), "{:?}", unmet(&spec, &up, Some("iptables"), true));

        assert_eq!(unmet(&NodeSpec::default(), &up, Some("iptables"), true).len(), 1);
        assert!(unmet(&spec, &wg::Status { up: false, ..Default::default() }, Some("iptables"), true)[0].contains("down"));
        assert!(unmet(&spec, &up, Some("nftables"), true)[0].contains("nftables"));
        assert!(unmet(&spec, &up, Some("iptables"), false)[0].contains("firewall rules"));
        let waiting = wg::Status { up: true, peers_configured: 2, peers_connected: 0, ..Default::default() };
        assert!(unmet(&spec, &waiting, Some("iptables"), true)[0].contains("handshake"));
    }
}
