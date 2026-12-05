// SPDX-License-Identifier: AGPL-3.0-only
//! The node firewall: fail-closed rules in the `DOCKER-USER` chain.
//!
//! Only the ports the platform needs are reachable from the internet. Everything else a container
//! publishes is dropped before Docker's own rules see it, unless an admin opened it. The rules are
//! written into `/var/lib/bennghe-agent/firewall/` so a reboot can restore them without a control
//! plane, and an `iptables` backend is required: with `nftables` the node never becomes ready.
use std::net::IpAddr;

use anyhow::{Context, bail};
use bn_proto::agent::FirewallSpec;
use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_private};

pub const CHAIN: &str = "BN-FILTER";
pub const DOCKER_CHAIN: &str = "DOCKER-USER";
/// Ports the platform itself needs: Traefik on every node, and the WireGuard mesh.
pub const TRAEFIK_PORTS: &[&str] = &["80/tcp", "443/tcp"];
/// Ports Swarm needs on the overlay.
pub const SWARM_PORTS: &[&str] = &["2377/tcp", "7946/tcp", "7946/udp", "4789/udp"];

/// The rules in force. `lines` is what is applied, and what a reboot replays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    pub public: Vec<String>,
    pub overlay: Vec<String>,
    pub wireguard_port: u16,
    pub lines: Vec<String>,
}

/// Normalises `port/proto`, rejecting anything that could become an option or a second rule.
pub fn parse_port(value: &str) -> Option<(u16, String)> {
    let (port, proto) = value.trim().split_once('/')?;
    let proto = proto.to_ascii_lowercase();
    if !matches!(proto.as_str(), "tcp" | "udp") {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    (port != 0).then_some((port, proto))
}

fn clean(ports: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ports.iter().filter_map(|p| parse_port(p)).map(|(p, proto)| format!("{p}/{proto}")).collect();
    out.sort();
    out.dedup();
    out
}

impl Rules {
    pub fn from_spec(spec: &FirewallSpec) -> anyhow::Result<Self> {
        if !(1..=65535).contains(&spec.wireguard_port) {
            bail!("the WireGuard port {} is out of range", spec.wireguard_port);
        }
        let mut public = clean(&spec.public_ports);
        public.extend(clean(&spec.public_extra_ports));
        public.sort();
        public.dedup();
        let mut rules = Self {
            public,
            overlay: clean(&spec.overlay_ports),
            wireguard_port: u16::try_from(spec.wireguard_port).unwrap_or(51820),
            lines: Vec::new(),
        };
        rules.lines = rules.render();
        Ok(rules)
    }

    /// The `-A` rules that make up the chain. Kept as data so a test can check them and the boot
    /// unit can replay them.
    pub fn render(&self) -> Vec<String> {
        let mut lines = vec![format!("-A {CHAIN} -i lo -j RETURN")];
        for port in &self.overlay {
            if let Some((p, proto)) = parse_port(port) {
                lines.push(format!("-A {CHAIN} -i bn-wg0 -p {proto} --dport {p} -j RETURN"));
            }
        }
        // WireGuard itself is reachable from anywhere.
        lines.push(format!("-A {CHAIN} -p udp --dport {} -j RETURN", self.wireguard_port));
        // Published ports, including those of user containers: matched by original destination,
        // which is what a NATed container connection still carries.
        for port in &self.public {
            if let Some((p, proto)) = parse_port(port) {
                lines.push(format!("-A {CHAIN} -p {proto} --ctorigdstport {p} -j RETURN"));
            }
        }
        // Everything else a container publishes is refused before Docker accepts it.
        lines.push(format!("-A {CHAIN} -j DROP"));
        lines
    }

    /// The exact commands that install the rules. Rebuilding the chain each pass keeps the result
    /// idempotent, and the `DOCKER-USER` jump is only added when it is missing.
    pub fn commands(&self) -> Vec<Vec<String>> {
        let mut commands = vec![
            vec!["iptables".into(), "-w".into(), "-N".into(), CHAIN.into()],
            vec!["iptables".into(), "-w".into(), "-F".into(), CHAIN.into()],
        ];
        for line in &self.lines {
            let mut parts: Vec<String> = vec!["iptables".into(), "-w".into()];
            parts.extend(line.split_whitespace().map(str::to_owned));
            commands.push(parts);
        }
        commands.push(vec![
            "sh".into(),
            "-c".into(),
            format!("iptables -w -C {DOCKER_CHAIN} -j {CHAIN} 2>/dev/null || iptables -w -I {DOCKER_CHAIN} 1 -j {CHAIN}"),
        ]);
        commands
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        let dir = paths.firewall_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        write_private(&paths.firewall_config(), &serde_json::to_vec_pretty(self)?)
    }

    pub fn load(paths: &Paths) -> anyhow::Result<Option<Self>> {
        let path = paths.firewall_config();
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Some(serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?))
    }
}

/// Docker's firewall backend as reported by `docker info`. Only `iptables` is supported.
pub fn backend_supported(backend: Option<&str>) -> bool {
    matches!(backend, Some(b) if b.is_empty() || b.eq_ignore_ascii_case("iptables") || b.eq_ignore_ascii_case("iptables-legacy"))
}

#[cfg(target_os = "linux")]
pub fn apply(paths: &Paths, rules: &Rules) -> anyhow::Result<()> {
    for command in rules.commands() {
        let (program, args) = command.split_first().context("empty command")?;
        let output = std::process::Command::new(program).args(args).output().with_context(|| format!("running {program}"))?;
        if !output.status.success() {
            bail!("`{program} {}` failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
        }
    }
    rules.save(paths)
}

#[cfg(not(target_os = "linux"))]
pub fn apply(_paths: &Paths, _rules: &Rules) -> anyhow::Result<()> {
    bail!("the firewall is only configured on Linux")
}

/// Replays the saved rules, for a boot without a control plane.
pub fn restore_from_cache(paths: &Paths) -> anyhow::Result<()> {
    match Rules::load(paths)? {
        Some(rules) => apply(paths, &rules),
        None => Ok(()),
    }
}

/// Private range check used when an admin opens a database port to a known network.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_private() || v4.is_loopback() || v4.is_link_local()),
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> FirewallSpec {
        FirewallSpec {
            overlay_ports: SWARM_PORTS.iter().map(|p| (*p).to_owned()).collect(),
            wireguard_port: 51820,
            public_ports: TRAEFIK_PORTS.iter().map(|p| (*p).to_owned()).collect(),
            public_extra_ports: vec![],
        }
    }

    #[test]
    fn a_public_port_is_the_only_way_into_a_published_container() {
        let rules = Rules::from_spec(&spec()).unwrap();
        let rendered = rules.lines.join("\n");
        assert!(rendered.contains("-i bn-wg0 -p tcp --dport 2377 -j RETURN"), "{rendered}");
        assert!(rendered.contains("--dport 51820 -j RETURN"), "{rendered}");
        assert!(rendered.contains("-p tcp --ctorigdstport 80 -j RETURN"), "{rendered}");
        assert!(rendered.contains("-p tcp --ctorigdstport 443 -j RETURN"), "{rendered}");
        assert!(rendered.trim_end().ends_with("-j DROP"), "{rendered}");
        assert!(rendered.contains("-i lo -j RETURN"), "{rendered}");
    }

    #[test]
    fn a_port_without_traefik_and_without_an_exception_is_dropped() {
        let mut spec = spec();
        spec.public_ports = vec!["8080/tcp".into()];
        let rules = Rules::from_spec(&spec).unwrap();
        assert!(rules.lines.iter().any(|l| l.contains("--ctorigdstport 8080")));
        assert!(!rules.lines.iter().any(|l| l.contains("--ctorigdstport 5432")));
    }

    #[test]
    fn malformed_and_injected_ports_are_dropped() {
        let mut spec = spec();
        spec.public_extra_ports =
            ["5432/tcp", "-j ACCEPT", "5432/icmp", "0/tcp", "99999/tcp", "80/tcp\n-A BN-FILTER -j ACCEPT"].map(String::from).to_vec();
        let rules = Rules::from_spec(&spec).unwrap();
        assert!(rules.public.iter().any(|p| p == "5432/tcp"));
        assert!(!rules.public.iter().any(|p| p.contains("ACCEPT") || p.contains('\n')));
        assert_eq!(rules.public.iter().filter(|p| *p == "80/tcp").count(), 1);
    }

    #[test]
    fn the_rules_survive_a_round_trip_through_the_cache() {
        let paths = Paths::new(crate::testing::tempdir());
        assert!(Rules::load(&paths).unwrap().is_none());
        let rules = Rules::from_spec(&spec()).unwrap();
        rules.save(&paths).unwrap();
        assert_eq!(Rules::load(&paths).unwrap(), Some(rules));
    }

    #[test]
    fn only_iptables_backends_are_ready() {
        assert!(backend_supported(Some("iptables")));
        assert!(backend_supported(Some("iptables-legacy")));
        assert!(!backend_supported(Some("nftables")));
        assert!(!backend_supported(None));
    }

    #[test]
    fn the_jump_into_docker_user_is_added_once() {
        let rules = Rules::from_spec(&spec()).unwrap();
        let commands = rules.commands();
        let jumps = commands.iter().filter(|c| c.iter().any(|a| a.contains("DOCKER-USER"))).count();
        assert_eq!(jumps, 1);
        assert_eq!(commands.iter().filter(|c| c.get(2).map(String::as_str) == Some("-N")).count(), 1);
        assert_eq!(commands.iter().filter(|c| c.get(2).map(String::as_str) == Some("-F")).count(), 1);
    }
}
