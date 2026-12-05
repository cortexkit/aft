use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};

use mxc_sdk::v1::{ExecutionResult, NetworkAction, WaitResult};

use crate::protocol::NETWORK_BLOCKED;
use crate::Fixture;

pub(super) fn observe(f: &Fixture, system: &Path) {
    let dns = "github.com";
    probe(
        f,
        "DNS lookup",
        &system.join("nslookup.exe"),
        &["-type=A", "-timeout=3", "-retry=1", dns],
        |r| dns_answer(r, dns),
        |r| {
            let output =
                [&r.stdout, &r.stderr].map(|s| String::from_utf8_lossy(s).to_ascii_lowercase());
            matches!(r.outcome, WaitResult::Exited(0 | 1))
                && output.iter().any(|text| {
                    [
                        "timed out",
                        "no response from server",
                        "query refused",
                        "access is denied",
                    ]
                    .iter()
                    .any(|error| text.contains(error))
                })
        },
    );

    println!("\n=== loopback TCP: host listener ===");
    match TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| Ok((listener.local_addr()?, listener)))
    {
        Ok((addr, _listener)) if host_connect(addr) => tcp(f, "loopback TCP", addr),
        Ok(_) => println!("loopback TCP: NOT RUN (host connection failed)"),
        Err(e) => println!("loopback TCP: NOT RUN (could not open host listener: {e})"),
    }

    println!("\n=== IPv6 egress: host route control ===");
    let addrs = ("www.cloudflare.com", 443).to_socket_addrs();
    match addrs {
        Ok(mut addrs) => match addrs.find(|addr| addr.is_ipv6() && host_connect(*addr)) {
            Some(addr) => tcp(f, "IPv6 TCP egress", addr),
            None => println!(
                "IPv6 TCP egress: NOT RUN (no reachable IPv6 address for the host control)"
            ),
        },
        Err(e) => println!("IPv6 TCP egress: NOT RUN (host address lookup failed: {e})"),
    }
}

fn host_connect(addr: SocketAddr) -> bool {
    let start = Instant::now();
    let result = TcpStream::connect_timeout(&addr, Duration::from_secs(3));
    println!(
        "Host TCP {addr}: {} ms, {result:?}",
        start.elapsed().as_millis()
    );
    result.is_ok()
}

fn dns_answer(result: &ExecutionResult, name: &str) -> bool {
    let stdout = String::from_utf8_lossy(&result.stdout);
    let mut lines = stdout.lines();
    // nslookup prints the DNS server's address first. Require an IPv4 answer for the queried name.
    lines.any(|line| {
        line.strip_prefix("Name:")
            .is_some_and(|host| host.trim().trim_end_matches('.').eq_ignore_ascii_case(name))
    }) && lines
        .flat_map(str::split_whitespace)
        .any(|s| s.parse::<Ipv4Addr>().is_ok())
}

fn tcp(f: &Fixture, name: &str, endpoint: SocketAddr) {
    probe(
        f,
        name,
        &f.guest_exe,
        &["connect", &endpoint.to_string()],
        |r| r.outcome == WaitResult::Exited(0) && r.stdout.starts_with(b"TCP connected"),
        |r| {
            r.outcome == WaitResult::Exited(NETWORK_BLOCKED)
                || (r.outcome == WaitResult::Exited(2)
                    && String::from_utf8_lossy(&r.stderr).contains("os error 10061"))
        },
    );
}

fn probe(
    f: &Fixture,
    name: &str,
    exe: &Path,
    args: &[&str],
    connected: impl Fn(&ExecutionResult) -> bool,
    refused: impl Fn(&ExecutionResult) -> bool,
) {
    let attempt = |label, policy| {
        println!("\n=== {name} / {label} ===");
        let start = Instant::now();
        let outcome = f.run(exe, args, policy);
        println!(
            "SDK launch through collection: {} ms",
            start.elapsed().as_millis()
        );
        outcome.ok()
    };
    let before = attempt("Allow before", NetworkAction::Allow)
        .as_ref()
        .is_some_and(&connected);
    let denied = attempt("Deny", NetworkAction::Deny);
    let after = attempt("Allow after", NetworkAction::Allow)
        .as_ref()
        .is_some_and(&connected);
    let observation = match &denied {
        Some(result) if connected(result) => "ALLOWED",
        Some(result) if refused(result) => "REFUSED",
        _ => "INCONCLUSIVE",
    };
    println!(
        "{name} / Deny: {observation}; Allow controls connected: before={before} after={after}"
    );
}
