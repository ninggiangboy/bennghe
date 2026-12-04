// SPDX-License-Identifier: AGPL-3.0-only
//! The two systemd notifications the agent needs: ready, and "still alive" for `WatchdogSec`.
//! The pings come from the event loop itself, so a hung agent stops sending them.
use std::{os::unix::net::UnixDatagram, time::Duration};

fn send(message: &str) {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else { return };
    let Ok(socket) = UnixDatagram::unbound() else { return };
    let bytes = path.as_encoded_bytes();
    #[cfg(target_os = "linux")]
    if let Some(name) = bytes.strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;
        if let Ok(address) = std::os::unix::net::SocketAddr::from_abstract_name(name) {
            let _ = socket.send_to_addr(message.as_bytes(), &address);
        }
        return;
    }
    let _ = bytes;
    let _ = socket.send_to(message.as_bytes(), &path);
}

pub fn ready() {
    send("READY=1");
}

/// Pings at half the interval systemd asked for. Never returns.
pub async fn watchdog() {
    let interval = std::env::var("WATCHDOG_USEC").ok().and_then(|v| v.parse::<u64>().ok()).map(Duration::from_micros);
    let Some(interval) = interval else { return std::future::pending().await };
    let mut tick = tokio::time::interval((interval / 2).max(Duration::from_millis(100)));
    loop {
        tick.tick().await;
        send("WATCHDOG=1");
    }
}
