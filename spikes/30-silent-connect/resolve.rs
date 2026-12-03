//! What `to_socket_addrs` yields for each `host:port` argument, in order,
//! with each IPv6 scope id, and how long the lookup took.
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Instant;

fn main() {
    for a in std::env::args().skip(1) {
        let t = Instant::now();
        let out = match a.to_socket_addrs() {
            Ok(list) => list
                .map(|s| match s {
                    SocketAddr::V4(v) => v.ip().to_string(),
                    SocketAddr::V6(v) => format!("{} scope={}", v.ip(), v.scope_id()),
                })
                .collect::<Vec<_>>()
                .join(", "),
            Err(e) => e.to_string(),
        };
        println!("{a} [{:.3} s] {out}", t.elapsed().as_secs_f64());
    }
}
