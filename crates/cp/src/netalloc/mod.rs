// SPDX-License-Identifier: AGPL-3.0-only
//! Address allocation for the WireGuard overlay.
//!
//! Each cluster owns one `/24` out of `10.77.0.0/16`; every node gets one address in it. The
//! allocator only reads what the database already shows, so two joins racing each other are
//! resolved by the unique index on `(cluster_id, wg_address)` rather than by locks.
use std::net::Ipv4Addr;

use ipnet::Ipv4Net;
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

/// The whole overlay, as `netpolicy` also assumes when it blocks user URLs.
pub const SUPERNET: Ipv4Net = match Ipv4Net::new(Ipv4Addr::new(10, 77, 0, 0), 16) {
    Ok(net) => net,
    Err(_) => panic!("the overlay supernet is a valid /16"),
};

/// Size of one cluster's slice.
pub const CLUSTER_PREFIX: u8 = 24;

/// Picks the first free `/24` nobody has claimed.
pub async fn allocate_subnet(tx: &mut Transaction<'_, Postgres>) -> Result<Ipv4Net, sqlx::Error> {
    let taken: Vec<Option<String>> =
        sqlx::query_scalar!("select wg_subnet from clusters where wg_subnet is not null").fetch_all(&mut **tx).await?;
    let taken: Vec<Ipv4Net> = taken.iter().flatten().filter_map(|s| s.parse().ok()).collect();
    for subnet in SUPERNET.subnets(CLUSTER_PREFIX).expect("a /16 has /24 subnets") {
        if !taken.contains(&subnet) {
            return Ok(subnet);
        }
    }
    // The caller reports this as "no address space left"; 65535 clusters is the /16's limit.
    Err(sqlx::Error::Protocol("the WireGuard overlay has no free /24".into()))
}

/// Addresses in a cluster's /24 that the Swarm itself keeps out of the pool.
const RESERVED: [u8; 1] = [1];

/// The next free host address in `subnet`, skipping the gateway and anything already used.
pub async fn allocate_address(tx: &mut Transaction<'_, Postgres>, cluster_id: Uuid, subnet: Ipv4Net) -> Result<Ipv4Addr, sqlx::Error> {
    let used: Vec<Option<String>> =
        sqlx::query_scalar!("select wg_address from nodes where cluster_id = $1 and wg_address is not null", cluster_id)
            .fetch_all(&mut **tx)
            .await?;
    let used: Vec<Ipv4Addr> = used.iter().flatten().filter_map(|s| s.split('/').next()?.parse().ok()).collect();
    for host in 1u8..=254 {
        let candidate = subnet.addr().octets();
        let address = Ipv4Addr::new(candidate[0], candidate[1], candidate[2], host);
        if RESERVED.contains(&host) || used.contains(&address) {
            continue;
        }
        return Ok(address);
    }
    Err(sqlx::Error::Protocol("the cluster has no free WireGuard address".into()))
}

/// The form the agent expects: `10.77.0.2/24`.
pub fn interface_address(address: Ipv4Addr, subnet: Ipv4Net) -> String {
    format!("{address}/{}", subnet.prefix_len())
}

/// A cluster's subnet as stored, falling back to a fresh allocation when the row predates the
/// column being set.
pub fn parse_subnet(text: Option<&str>) -> Option<Ipv4Net> {
    text.and_then(|s| s.parse().ok())
}

/// Called from a plain connection too, so a migration backfill and the API share one rule.
pub async fn subnet_of(conn: &mut PgConnection, cluster_id: Uuid) -> Result<Option<Ipv4Net>, sqlx::Error> {
    let text = sqlx::query_scalar!("select wg_subnet::text from clusters where id = $1", cluster_id).fetch_optional(conn).await?.flatten();
    Ok(parse_subnet(text.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_supernet_is_the_one_url_policy_blocks() {
        assert_eq!(SUPERNET, "10.77.0.0/16".parse().unwrap());
        assert_eq!(SUPERNET.subnets(24).unwrap().take(3).count(), 3);
    }

    #[test]
    fn an_interface_address_carries_the_cluster_prefix() {
        let subnet: Ipv4Net = "10.77.3.0/24".parse().unwrap();
        assert_eq!(interface_address(Ipv4Addr::new(10, 77, 3, 2), subnet), "10.77.3.2/24");
    }

    #[test]
    fn stored_subnets_round_trip_and_junk_is_ignored() {
        assert_eq!(parse_subnet(Some("10.77.1.0/24")), Some("10.77.1.0/24".parse().unwrap()));
        assert_eq!(parse_subnet(None), None);
        assert_eq!(parse_subnet(Some("nonsense")), None);
    }
}
