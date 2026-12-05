use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::Duration;
use std::{fs, thread};

use anyhow::ensure;
use mxc_sdk::v1::{
    ContainerRequest, Containment, NetworkAction, NetworkIngressPolicy, NetworkRuntimeConfig,
};

use crate::{loopback_socket as socket, path, Fixture, Result};

use NetworkAction::{Allow, Deny};

#[derive(Clone, Copy)]
struct Ingress {
    label: &'static str,
    default: Option<NetworkAction>,
    host_loopback: Option<NetworkAction>,
}

const BASE: Ingress = Ingress {
    label: "ingress omitted",
    default: None,
    host_loopback: None,
};
const PRIVATE: Ingress = Ingress {
    label: "private-network allow",
    default: Some(Allow),
    host_loopback: Some(Deny),
};
const HOST: Ingress = Ingress {
    label: "host-loopback allow",
    default: Some(Deny),
    host_loopback: Some(Allow),
};
const BOTH: Ingress = Ingress {
    label: "private-network and host-loopback allow",
    default: Some(Allow),
    host_loopback: Some(Allow),
};
const DIRECT: [Ingress; 4] = [BASE, PRIVATE, HOST, BOTH];

pub(super) fn observe(f: &Fixture) -> Result<i32> {
    ensure!(
        f.win32k_diagnostic,
        "loopback probe requires Win32k allowed"
    );
    println!("Win32k allowed (ui.disable = false); ProcessContainer");
    fs::create_dir(&f.rw)?;
    fs::create_dir(&f.ro)?;
    fs::write(f.rw.join("denied.txt"), "original")?;

    let mut controls_ok = true;
    for (family, ip) in [
        ("IPv4", IpAddr::from(Ipv4Addr::LOCALHOST)),
        ("IPv6", IpAddr::from(Ipv6Addr::LOCALHOST)),
    ] {
        case(family, "host control", "TCP round trip");
        let control = socket::same_process(ip);
        note_result("Host control", &control);
        controls_ok &= control.is_ok();

        for (egress, ingress) in [
            (Allow, BASE),
            (Deny, BASE),
            (Allow, PRIVATE),
            (Allow, HOST),
            (Deny, HOST),
            (Allow, BOTH),
        ] {
            for mode in ["loopback-self", "loopback-split"] {
                case(
                    family,
                    mode,
                    &format!("egress {egress:?}, {}", ingress.label),
                );
                let request = guest_request(f, &[mode, &ip.to_string()], egress, ingress);
                let _ = super::run(request);
            }
        }

        for (i, ingress) in DIRECT.into_iter().enumerate() {
            case(family, "guest to host", ingress.label);
            guest_to_host(f, ip, ingress, None, false);
            case(family, "host to guest", ingress.label);
            host_to_guest(
                f,
                ip,
                ingress,
                &f.rw.join(format!("host-to-{family}-{i}.ready")),
            );
        }
        for cap in ["privateNetworkClientServer", "networkLoopback"] {
            case(family, "guest to host", &format!("raw capability {cap}"));
            guest_to_host(f, ip, BASE, Some(cap), false);
        }
        case(family, "guest to host", "identity-less proxy (egress Deny)");
        guest_to_host(f, ip, BOTH, None, true);
    }
    Ok(i32::from(!controls_ok))
}

fn case(family: &str, direction: &str, policy: &str) {
    println!("\n=== {family} / {direction} / {policy} ===");
}

fn guest_request(
    f: &Fixture,
    args: &[&str],
    egress: NetworkAction,
    ingress: Ingress,
) -> ContainerRequest {
    let mut request = f.request(&f.guest_exe, args, egress);
    if ingress.default.is_some() || ingress.host_loopback.is_some() {
        request.network.as_mut().unwrap().ingress = Some(NetworkIngressPolicy {
            default: ingress.default,
            host_loopback: ingress.host_loopback,
        });
    }
    request
}

fn guest_to_host(f: &Fixture, ip: IpAddr, ingress: Ingress, raw_cap: Option<&str>, proxy: bool) {
    let (listener, addr) = match socket::listen(ip) {
        Ok(bound) => bound,
        Err(error) => {
            println!("Guest client NOT RUN: host listener setup: {error:#}");
            return;
        }
    };
    let egress = if proxy { Deny } else { Allow };
    let mut request = guest_request(f, &["loopback-client", &addr.to_string()], egress, ingress);
    if let Some(cap) = raw_cap {
        // Directional policy owns network capabilities; check that a raw
        // capability is not an alternative to selecting the corresponding policy.
        let Containment::ProcessContainer(config) = &mut request.containment else {
            unreachable!();
        };
        config.capabilities.push(cap.to_owned());
    }
    if proxy {
        request.network.as_mut().unwrap().runtime_config = Some(NetworkRuntimeConfig {
            network_proxy: Some(format!("http://{addr}")),
        });
    }
    let timeout = Duration::from_millis(u64::from(request.timeout_ms.unwrap()));
    thread::scope(|scope| {
        let guest = scope.spawn(|| super::run(request));
        let result = socket::serve_until(&listener, timeout, || guest.is_finished());
        let _ = guest.join().expect("guest launcher thread panicked");
        note_result("Host server", &result);
    });
}

fn host_to_guest(f: &Fixture, ip: IpAddr, ingress: Ingress, ready: &Path) {
    let request = guest_request(
        f,
        &["loopback-server", &ip.to_string(), path(ready)],
        Allow,
        ingress,
    );
    thread::scope(|scope| {
        let guest = scope.spawn(|| super::run(request));
        let result = match socket::wait_ready(ready, || Ok(guest.is_finished())) {
            Ok(addr) => Some(socket::client(addr)),
            Err(error) => {
                println!("Host client NOT RUN: {error:#}");
                None
            }
        };
        let _ = guest.join().expect("guest launcher thread panicked");
        if let Some(result) = result {
            note_result("Host client", &result);
        }
    });
}

fn note_result(label: &str, result: &Result<()>) {
    match result {
        Ok(()) => println!("{label}: success"),
        Err(error) => println!("{label}: {error:#}"),
    }
}
