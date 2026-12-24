//! Where a fetch may connect to: the addresses that the check against private
//! hosts approved, and the proxy that a request takes.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aft_base::outbound_proxy::{self, Proxy};
use url::Url;

/// How long the lookup of a name may take when a proxy could also resolve it.
/// Behind a company proxy the computer's own name server often doesn't know
/// internet names, and some never answer.
pub(crate) const LOOKUP_LIMIT_WITH_PROXY: Duration = Duration::from_secs(3);

/// Domains that only ever lead to this computer or into the local network.
const PRIVATE_DOMAINS: [&str; 5] = ["localhost", "localdomain", "local", "internal", "home.arpa"];

/// Whether a proxy may resolve `host`, a name that can't be resolved here. Its
/// address can't be checked then, so names that can only mean something private
/// are refused: those without a dot, those in a private domain, and those that end
/// in a number, which many programs read as an IPv4 address (`127.1`).
pub(crate) fn proxy_may_resolve(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let Some((_, last)) = host.rsplit_once('.') else {
        return false;
    };
    let is_number = last.starts_with("0x") || last.bytes().all(|byte| byte.is_ascii_digit());
    let is_private = PRIVATE_DOMAINS.iter().any(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|front| front.is_empty() || front.ends_with('.'))
    });
    !is_number && !is_private
}

/// Host names the SSRF check resolved and approved during one fetch, with
/// the addresses it approved. The resolver hands reqwest exactly these, so
/// the connection cannot reach an address that a second lookup returned (a
/// DNS-rebinding answer), and a redirect back to the same host needs no new
/// lookup.
///
/// It also keeps the check's choice of a proxy for each server. reqwest gets
/// that choice instead of making one of its own: if the computer's proxy
/// settings changed in between, it would connect directly to a host whose
/// address nobody has checked.
#[derive(Default)]
pub(super) struct ApprovedHosts {
    /// A name without addresses can only be resolved by the proxy.
    addresses: Mutex<HashMap<String, Vec<IpAddr>>>,
    /// `None` stands for a direct connection.
    routes: Mutex<HashMap<Server, Option<Proxy>>>,
}

/// Scheme, host and port.
type Server = (String, String, u16);

fn server(url: &Url) -> Option<Server> {
    Some((
        url.scheme().to_owned(),
        url.host_str()?.to_owned(),
        url.port_or_known_default()?,
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ApprovedHosts {
    pub(super) fn get(&self, host: &str) -> Option<Vec<IpAddr>> {
        lock(&self.addresses).get(host).cloned()
    }

    pub(super) fn insert(&self, host: &str, addresses: Vec<IpAddr>) {
        lock(&self.addresses).insert(host.to_string(), addresses);
    }

    /// Let requests to the server of `url` go through `proxy`, or directly.
    pub(super) fn set_route(&self, url: &Url, proxy: Option<Proxy>) {
        if let Some(server) = server(url) {
            lock(&self.routes).insert(server, proxy);
        }
    }

    /// The proxy that requests to `url` take.
    pub(super) fn proxy(&self, url: &Url) -> Option<Proxy> {
        lock(&self.routes).get(&server(url)?).cloned().flatten()
    }

    /// The setting for the fetch's HTTP client. A server that the check hasn't
    /// seen can't be reached at all.
    pub(super) fn client_proxy(self: &std::sync::Arc<Self>) -> reqwest::Proxy {
        let approved = self.clone();
        outbound_proxy::for_reqwest_with(move |url| {
            let route = server(url).and_then(|server| lock(&approved.routes).get(&server).cloned());
            match route {
                Some(proxy) => proxy.as_ref().map(outbound_proxy::address),
                None => Some(outbound_proxy::nowhere()),
            }
        })
    }
}
