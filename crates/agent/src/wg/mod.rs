// SPDX-License-Identifier: AGPL-3.0-only
//! The WireGuard mesh interface `bn-wg0`.
//!
//! The private key and the last applied peer list live in `/var/lib/bennghe-agent/wg/`, so the
//! interface can be rebuilt at boot by `bn-wg-up.service` before Docker starts and without a
//! control plane. Peers are only ever read from a signed desired state; the file is a cache of
//! the last accepted one.
use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
};

use anyhow::{Context, bail};
use bn_proto::agent::{WireguardPeer, WireguardSpec, WireguardStatus};
use serde::{Deserialize, Serialize};

use crate::config::{Paths, write_private};

pub const INTERFACE: &str = "bn-wg0";

/// One peer of the mesh, as stored locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub public_key: String,
    pub endpoint: Option<String>,
    pub allowed_ips: Vec<String>,
    pub keepalive: bool,
}

/// Everything needed to rebuild the interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub address: String,
    pub mtu: u32,
    pub listen_port: u16,
    pub peers: Vec<Peer>,
}

impl Config {
    /// Converts the signed spec, keeping only peers that carry a valid key and addresses.
    pub fn from_spec(spec: &WireguardSpec) -> anyhow::Result<Self> {
        let address = spec.address.trim();
        if !address.parse::<ipnet::Ipv4Net>().is_ok_and(|n| n.prefix_len() == 24) {
            bail!("`{address}` is not an IPv4 /24 address");
        }
        let mtu = u32::try_from(spec.mtu).unwrap_or(0);
        if !(576..=9000).contains(&mtu) {
            bail!("MTU {mtu} is out of range");
        }
        let listen_port = u16::try_from(spec.listen_port).context("the listen port is out of range")?;
        let mut peers = Vec::with_capacity(spec.peers.len());
        for peer in &spec.peers {
            let Some(parsed) = ValidPeer::parse(peer) else { continue };
            peers.push(parsed.peer);
        }
        Ok(Self { address: address.to_owned(), mtu, listen_port, peers })
    }

    /// The same shape as a `wg-quick` file, written for the boot unit and for operators.
    pub fn to_wg_quick(&self, private_key: &str) -> String {
        let mut out = String::new();
        out.push_str("[Interface]\n");
        out.push_str(&format!("PrivateKey = {private_key}\n"));
        out.push_str(&format!("Address = {}\n", self.address));
        out.push_str(&format!("ListenPort = {}\n", self.listen_port));
        out.push_str(&format!("MTU = {}\n", self.mtu));
        for peer in &self.peers {
            out.push_str("\n[Peer]\n");
            out.push_str(&format!("PublicKey = {}\n", peer.public_key));
            if let Some(endpoint) = &peer.endpoint {
                out.push_str(&format!("Endpoint = {endpoint}\n"));
            }
            if !peer.allowed_ips.is_empty() {
                out.push_str(&format!("AllowedIPs = {}\n", peer.allowed_ips.join(", ")));
            }
            if peer.keepalive {
                out.push_str("PersistentKeepalive = 25\n");
            }
        }
        out
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        let dir = paths.wg_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        write_private(&paths.wg_config(), &serde_json::to_vec_pretty(self)?)
    }

    pub fn load(paths: &Paths) -> anyhow::Result<Option<Self>> {
        let path = paths.wg_config();
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Some(serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?))
    }
}

/// A peer that passed validation, so the apply step never handles a half-valid entry.
struct ValidPeer {
    peer: Peer,
}

impl ValidPeer {
    fn parse(peer: &WireguardPeer) -> Option<Self> {
        let key = peer.public_key.trim();
        if key.is_empty() || key.len() > 64 {
            return None;
        }
        let endpoint = match peer.endpoint.trim() {
            "" => None,
            value => {
                let address: SocketAddr = value.parse().ok()?;
                Some(address.to_string())
            }
        };
        let mut allowed_ips = Vec::with_capacity(peer.allowed_ips.len());
        for ip in &peer.allowed_ips {
            let net: ipnet::IpNet = ip.trim().parse().ok()?;
            if !matches!(net, ipnet::IpNet::V4(_)) {
                // The mesh is IPv4 only, as the plan requires.
                continue;
            }
            allowed_ips.push(net.to_string());
        }
        Some(Self { peer: Peer { public_key: key.to_owned(), endpoint, allowed_ips, keepalive: peer.keepalive } })
    }
}

/// Where a peer can be reached from outside, for the path MTU probe.
#[allow(dead_code)]
pub fn endpoint_ip(peer: &Peer) -> Option<IpAddr> {
    peer.endpoint.as_deref()?.parse::<SocketAddr>().ok().map(|a| a.ip())
}

/// The path MTU check that protects a join: the smallest measured MTU must cover the cluster MTU.
/// Unreachable peers are reported separately and do not block the join, because a node that has
/// not joined yet cannot know every address.
pub fn mtu_verdict(required: u32, measured: &[(String, Option<u32>)]) -> Result<(), String> {
    let mut too_small = Vec::new();
    let mut unknown = Vec::new();
    for (peer, mtu) in measured {
        match mtu {
            Some(mtu) if *mtu < required => too_small.push(format!("{peer} ({mtu})")),
            Some(_) => {}
            None => unknown.push(peer.clone()),
        }
    }
    if !too_small.is_empty() {
        return Err(format!(
            "the path MTU to {} is below the cluster MTU of {required}; lower the cluster MTU first",
            too_small.join(", ")
        ));
    }
    if !unknown.is_empty() {
        tracing::warn!(peers = ?unknown, "could not measure the path MTU to some peers");
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub up: bool,
    pub public_key: String,
    pub address: String,
    pub listen_port: u32,
    pub mtu: u32,
    pub peers_connected: u32,
    pub peers_configured: u32,
}

impl Status {
    pub fn into_proto(self) -> WireguardStatus {
        WireguardStatus {
            up: self.up,
            public_key: self.public_key,
            address: self.address,
            listen_port: i32::try_from(self.listen_port).unwrap_or(0),
            mtu: i32::try_from(self.mtu).unwrap_or(0),
            peers_connected: i32::try_from(self.peers_connected).unwrap_or(i32::MAX),
            peers_configured: i32::try_from(self.peers_configured).unwrap_or(i32::MAX),
        }
    }
}

/// The private key, created once and never sent anywhere.
pub fn load_or_create_private_key(paths: &Paths) -> anyhow::Result<String> {
    let path = paths.wg_private_key();
    match std::fs::read_to_string(&path) {
        Ok(key) => Ok(key.trim().to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let dir = paths.wg_dir();
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            let key = new_private_key()?;
            write_private(&path, format!("{key}\n").as_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[cfg(target_os = "linux")]
fn new_private_key() -> anyhow::Result<String> {
    use wireguard_control::Key;
    Ok(Key::generate_private().to_base64())
}

#[cfg(not(target_os = "linux"))]
fn new_private_key() -> anyhow::Result<String> {
    anyhow::bail!("WireGuard keys are only created on Linux")
}

#[cfg(target_os = "linux")]
fn public_of(private: &str) -> anyhow::Result<String> {
    use wireguard_control::{Key, KeyPair};
    let key = Key::from_base64(private).map_err(|e| anyhow::anyhow!("the private key is not valid: {e}"))?;
    Ok(KeyPair::from_private(key).public.to_base64())
}

#[cfg(not(target_os = "linux"))]
fn public_of(_private: &str) -> anyhow::Result<String> {
    anyhow::bail!("WireGuard is only available on Linux")
}

/// The public key of this node, derived from the stored private key.
pub fn public_key(paths: &Paths) -> anyhow::Result<String> {
    public_of(&load_or_create_private_key(paths)?)
}

/// Applies a configuration to the kernel interface. Idempotent: applying the same config twice
/// changes nothing.
#[cfg(target_os = "linux")]
pub fn apply(private_key: &str, config: &Config) -> anyhow::Result<()> {
    use wireguard_control::{Backend, DeviceUpdate, InterfaceName, Key, KeyPair, PeerConfigBuilder};

    let key = Key::from_base64(private_key).map_err(|e| anyhow::anyhow!("the private key is not valid: {e}"))?;
    let keypair = KeyPair::from_private(key);
    let name: InterfaceName = INTERFACE.parse().map_err(|e| anyhow::anyhow!("bad interface name: {e:?}"))?;
    let mut update = DeviceUpdate::new().set_keypair(keypair).set_listen_port(config.listen_port).replace_peers();
    for peer in &config.peers {
        let key = Key::from_base64(&peer.public_key).map_err(|e| anyhow::anyhow!("peer key is not valid: {e}"))?;
        let mut builder = PeerConfigBuilder::new(&key).replace_allowed_ips();
        for ip in &peer.allowed_ips {
            let net: ipnet::IpNet = ip.parse().context("peer allowed IP")?;
            builder = builder.add_allowed_ip(net.addr(), net.prefix_len());
        }
        if let Some(endpoint) = &peer.endpoint {
            builder = builder.set_endpoint(endpoint.parse().context("peer endpoint")?);
        }
        if peer.keepalive {
            builder = builder.set_persistent_keepalive_interval(25);
        }
        update = update.add_peer(builder);
    }
    update.apply(&name, Backend::Kernel).with_context(|| format!("applying {INTERFACE}"))?;
    set_mtu_and_address(config).with_context(|| format!("addressing {INTERFACE}"))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn apply(_private_key: &str, _config: &Config) -> anyhow::Result<()> {
    bail!("WireGuard is only available on Linux")
}

/// Sets the address and MTU through netlink. `wireguard-control` creates the device but leaves
/// addressing to the caller.
#[cfg(target_os = "linux")]
fn set_mtu_and_address(config: &Config) -> anyhow::Result<()> {
    use futures_util::TryStreamExt;
    use rtnetlink::{LinkMessageBuilder, LinkUnspec};

    let rt = tokio::runtime::Handle::try_current().map_err(|_| anyhow::anyhow!("no runtime for netlink"))?;
    let net: ipnet::Ipv4Net = config.address.parse().context("the interface address")?;
    let mtu = config.mtu;
    rt.block_on(async move {
        let (connection, handle, _) = rtnetlink::new_connection().context("opening netlink")?;
        tokio::spawn(connection);
        let mut links = handle.link().get().match_name(INTERFACE.to_owned()).execute();
        let link = links.try_next().await.context("looking up the interface")?.context("the interface disappeared")?;
        let index = link.header.index;
        // `ip link set bn-wg0 mtu <mtu> up`
        let message = LinkMessageBuilder::<LinkUnspec>::new().index(index).mtu(mtu).up().build();
        handle.link().set(message).execute().await.context("setting the MTU")?;
        // `ip addr replace 10.77.0.2/24 dev bn-wg0`
        let existing = handle.address().get().set_link_index_filter(index).execute().try_collect::<Vec<_>>().await.context("listing addresses")?;
        let wanted = net.addr();
        if !existing.iter().any(|a| a.header.prefix_len == net.prefix_len() && a.attributes.iter().any(|attr| matches!(attr, rtnetlink::packet_route::address::AddressAttribute::Address(ip) if *ip == std::net::IpAddr::V4(wanted))))
        {
            handle
                .address()
                .add(index, std::net::IpAddr::V4(wanted), net.prefix_len())
                .execute()
                .await
                .context("adding the interface address")?;
        }
        anyhow::Ok(())
    })
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
fn set_mtu_and_address(_config: &Config) -> anyhow::Result<()> {
    bail!("WireGuard is only available on Linux")
}

/// The interface as the kernel sees it.
#[cfg(target_os = "linux")]
pub fn status(config: Option<&Config>) -> anyhow::Result<Status> {
    use wireguard_control::{Backend, Device, InterfaceName};
    let name: InterfaceName = INTERFACE.parse().map_err(|e| anyhow::anyhow!("bad interface name: {e:?}"))?;
    match Device::get(&name, Backend::Kernel) {
        Ok(device) => {
            let now = std::time::SystemTime::now();
            let connected = device
                .peers
                .iter()
                .filter(|p| p.stats.last_handshake_time.map(|at| now.duration_since(at).is_ok_and(|d| d.as_secs() < 180)).unwrap_or(false))
                .count();
            Ok(Status {
                up: true,
                public_key: device.public_key.map(|k| k.to_base64()).unwrap_or_default(),
                address: config.map(|c| c.address.clone()).unwrap_or_default(),
                listen_port: u32::from(device.listen_port.unwrap_or(0)),
                mtu: config.map(|c| c.mtu).unwrap_or(0),
                peers_connected: u32::try_from(connected).unwrap_or(0),
                peers_configured: u32::try_from(device.peers.len()).unwrap_or(0),
            })
        }
        Err(_) => Ok(Status { mtu: config.map(|c| c.mtu).unwrap_or(0), ..Status::default() }),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn status(config: Option<&Config>) -> anyhow::Result<Status> {
    Ok(Status { mtu: config.map(|c| c.mtu).unwrap_or(0), ..Status::default() })
}

/// Measures the path MTU to each reachable peer endpoint. A UDP socket connected to the peer
/// lets the kernel report the discovered MTU (`IP_MTU`), which needs no privileges.
#[cfg(target_os = "linux")]
pub async fn measure_path_mtu(peers: &[Peer]) -> Vec<(String, Option<u32>)> {
    use rustix::net::{AddressFamily, SocketType, connect, send, socket, sockopt};

    let mut out = Vec::with_capacity(peers.len());
    for peer in peers {
        let Some(endpoint) = peer.endpoint.as_ref().and_then(|e| e.parse::<std::net::SocketAddr>().ok()) else { continue };
        let Some(std::net::SocketAddr::V4(address)) = Some(endpoint) else { continue };
        let label = address.ip().to_string();
        let mtu = tokio::task::spawn_blocking(move || {
            // Kernel backend only; a userspace interface cannot report a path MTU.
            // A DGRAM socket with no explicit protocol is UDP, which is all this needs.
            let fd = socket(AddressFamily::INET, SocketType::DGRAM, None).ok()?;
            connect(&fd, &address).ok()?;
            // A datagram near the cluster MTU makes the kernel learn the path MTU.
            let _ = send(&fd, &[0u8; 1200], rustix::net::SendFlags::empty());
            sockopt::ip_mtu(&fd).ok()
        })
        .await
        .ok()
        .flatten();
        out.push((label, mtu));
    }
    out
}

#[cfg(not(target_os = "linux"))]
pub async fn measure_path_mtu(peers: &[Peer]) -> Vec<(String, Option<u32>)> {
    peers.iter().filter_map(endpoint_ip).map(|ip| (ip.to_string(), None)).collect()
}

/// Rebuilds the interface from the local cache, for `bn-wg-up.service`.
pub fn up_from_cache(paths: &Paths) -> anyhow::Result<()> {
    let Some(config) = Config::load(paths)? else {
        bail!("no WireGuard configuration has been applied yet");
    };
    let key = load_or_create_private_key(paths)?;
    apply(&key, &config)
}

/// Writes the interface as a `wg-quick` file next to the cached state, for debugging.
pub fn save_operator_copy(paths: &Paths, config: &Config, private_key: &str) -> anyhow::Result<()> {
    let dir = paths.wg_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    write_private(&dir.join("bn-wg0.conf"), config.to_wg_quick(private_key).as_bytes())
}

/// Parses an interface address into the peer form used in allowed IPs.
pub fn peer_allowed_ip(address: &str) -> Option<String> {
    let net: ipnet::Ipv4Net = address.parse().ok()?;
    Some(format!("{}/32", net.addr()))
}

/// The directory that holds the interface state must stay private.
pub fn ensure_private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).with_context(|| format!("securing {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(key: &str, endpoint: Option<&str>, ips: &[&str]) -> WireguardPeer {
        WireguardPeer {
            public_key: key.into(),
            endpoint: endpoint.unwrap_or_default().into(),
            allowed_ips: ips.iter().map(|s| (*s).to_owned()).collect(),
            keepalive: false,
        }
    }

    fn spec() -> WireguardSpec {
        WireguardSpec {
            interface: INTERFACE.into(),
            address: "10.77.0.2/24".into(),
            mtu: 1420,
            listen_port: 51820,
            peers: vec![peer("KEYONE=", Some("203.0.113.5:51820"), &["10.77.0.1/32"]), peer("KEYTWO=", None, &["10.77.0.3/32"])],
            required_mtu: 1420,
        }
    }

    #[test]
    fn a_spec_becomes_a_valid_config_and_rejects_bad_ones() {
        let config = Config::from_spec(&spec()).unwrap();
        assert_eq!(config.address, "10.77.0.2/24");
        assert_eq!(config.peers.len(), 2);
        assert_eq!(config.peers[0].endpoint.as_deref(), Some("203.0.113.5:51820"));
        assert_eq!(config.peers[1].allowed_ips, ["10.77.0.3/32"]);

        let mut bad = spec();
        bad.address = "10.77.0.2/16".into();
        assert!(Config::from_spec(&bad).is_err());
        let mut bad = spec();
        bad.mtu = 0;
        assert!(Config::from_spec(&bad).is_err());
        let mut bad = spec();
        bad.listen_port = 0;
        assert!(Config::from_spec(&bad).is_ok(), "port 0 only means a random port");
        let mut bad = spec();
        bad.listen_port = -1;
        assert!(Config::from_spec(&bad).is_err());
    }

    #[test]
    fn invalid_peers_are_skipped_not_fatal() {
        let mut spec = spec();
        spec.peers.push(peer("", None, &[]));
        spec.peers.push(peer("K", Some("not-an-address"), &[]));
        let config = Config::from_spec(&spec).unwrap();
        assert_eq!(config.peers.len(), 2);
    }

    #[test]
    fn the_operator_copy_looks_like_a_wg_quick_file() {
        let config = Config::from_spec(&spec()).unwrap();
        let text = config.to_wg_quick("PRIVATE=");
        assert!(text.contains("[Interface]\nPrivateKey = PRIVATE=\n"));
        assert!(text.contains("Address = 10.77.0.2/24\nListenPort = 51820\nMTU = 1420\n"));
        assert!(text.contains("[Peer]\nPublicKey = KEYONE=\nEndpoint = 203.0.113.5:51820\nAllowedIPs = 10.77.0.1/32\n"));
    }

    #[test]
    fn the_config_survives_a_round_trip_through_the_cache() {
        let paths = Paths::new(crate::testing::tempdir());
        assert_eq!(Config::load(&paths).unwrap(), None);
        let config = Config::from_spec(&spec()).unwrap();
        config.save(&paths).unwrap();
        assert_eq!(Config::load(&paths).unwrap(), Some(config));
    }

    #[test]
    fn a_small_path_mtu_blocks_a_join_and_unknown_peers_do_not() {
        assert!(mtu_verdict(1420, &[("a".into(), Some(1500)), ("b".into(), None)]).is_ok());
        let error = mtu_verdict(1420, &[("a".into(), Some(1400))]).unwrap_err();
        assert!(error.contains("a (1400)") && error.contains("1420"), "{error}");
    }

    #[test]
    fn peer_allowed_ips_strip_the_interface_prefix() {
        assert_eq!(peer_allowed_ip("10.77.0.2/24").as_deref(), Some("10.77.0.2/32"));
        assert_eq!(peer_allowed_ip("nonsense"), None);
    }
}
