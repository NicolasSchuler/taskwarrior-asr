//! A server address that refuses connections, shared by `tests/support` and the crate's own unit
//! tests (`src/lib.rs` includes this file under `cfg(test)`).
//!
//! Tests about an unreachable server used the fixed ports 1 and 9, which a system service may
//! own. A port that was bound and closed is no better on Linux: it comes from the range the system
//! hands out for port 0, so the mock server of a test running alongside can be given it a moment
//! later. The port here lies below the ranges Linux (32768-60999) and macOS (49152-65535) hand
//! out, and refused a connection when it was chosen.
#![allow(dead_code)]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::OnceLock;
use std::time::Duration;

/// Ports tried, from a start that differs between test processes.
const FIRST: u16 = 20_000;
const COUNT: u16 = 10_000;

/// `127.0.0.1:PORT`, where nothing accepts a connection. Chosen once per process.
pub fn unreachable_addr() -> SocketAddr {
    static ADDR: OnceLock<SocketAddr> = OnceLock::new();
    *ADDR.get_or_init(|| {
        let offset = (std::process::id() % u32::from(COUNT)) as u16;
        (0..COUNT)
            .map(|i| FIRST + (offset + i) % COUNT)
            .map(|port| SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .find(|addr| {
                matches!(
                    TcpStream::connect_timeout(addr, Duration::from_secs(1)),
                    Err(err) if err.kind() == ErrorKind::ConnectionRefused
                )
            })
            .expect("no local port refuses connections")
    })
}

/// The base URL (with `/v1`) of a server that cannot be reached: connecting is refused.
pub fn unreachable_url() -> String {
    format!("http://{}/v1", unreachable_addr())
}
