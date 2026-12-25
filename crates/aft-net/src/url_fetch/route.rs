//! Where a fetch may connect to: the addresses that the check against private
//! hosts approved, and the proxy that a request takes.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use aft_base::outbound_proxy::{self, Proxy};
use reqwest::header::HeaderValue;
use url::Url;

use super::{lookup_host, HostLookup};

/// The refusal of an `http://` page whose name can't be looked up here when a proxy
/// is set. The certificate of an `https://` server proves its name, so there the proxy
/// may resolve it.
pub(super) const NOT_LOOKED_UP: &str = "This computer can't look up {host}, so AFT can't check where this http:// address leads. Use https:// if the site has it.";

/// How long the lookup of a name may take when a proxy could also resolve it.
/// Behind a company proxy the computer's own name server often doesn't know
/// internet names, and some never answer.
pub(crate) const LOOKUP_LIMIT_WITH_PROXY: Duration = Duration::from_secs(3);

/// Domains that only ever lead to this computer or into the local network.
const PRIVATE_DOMAINS: [&str; 5] = ["localhost", "localdomain", "local", "internal", "home.arpa"];

/// Looks up `host` on a helper thread, because the system's resolver has no time
/// limit. `None` if it hasn't answered within `limit`.
pub(crate) fn look_up(
    host: &str,
    lookup: Option<HostLookup>,
    limit: Duration,
) -> Option<io::Result<Vec<IpAddr>>> {
    let (sender, receiver) = mpsc::channel();
    let host = host.to_owned();
    thread::spawn(move || {
        let _ = sender.send(lookup_host(&host, lookup.as_ref()));
    });
    receiver.recv_timeout(limit).ok()
}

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

/// Host names that the check against private addresses resolved and approved during
/// one fetch, with the addresses it approved. The resolver hands reqwest exactly
/// these, so a direct connection cannot reach an address that a second lookup
/// returned (a DNS-rebinding answer), and a redirect back to the same host needs no
/// new lookup.
///
/// A proxy would look the name up a second time and could get another answer. For
/// `https://` that is harmless, because the certificate proves the name. For
/// `http://` nothing does, so the proxy gets the approved address instead of the
/// name, see [`Self::for_proxy`].
///
/// It also keeps the check's choice of a proxy for each server. reqwest gets
/// that choice instead of making one of its own: if the computer's proxy
/// settings changed in between, it would connect directly to a host whose
/// address nobody has checked.
#[derive(Default)]
pub(super) struct ApprovedHosts {
    /// A name without addresses can only be resolved by the proxy.
    addresses: Mutex<HashMap<String, Vec<IpAddr>>>,
    routes: Mutex<HashMap<Server, Route>>,
}

#[derive(Clone)]
struct Route {
    /// `None` stands for a direct connection.
    proxy: Option<Proxy>,
    /// The address that the proxy gets instead of the name.
    address: Option<IpAddr>,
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

fn with_host(url: &Url, address: IpAddr) -> Option<Url> {
    let mut url = url.clone();
    url.set_ip_host(address).ok()?;
    Some(url)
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

    /// Let requests to the server of `url` go through `proxy`, or directly. The
    /// proxy gets `address` instead of the server's name, if there is one.
    pub(super) fn set_route(&self, url: &Url, proxy: Option<Proxy>, address: Option<IpAddr>) {
        let address = address.filter(|_| proxy.is_some());
        let route = Route { proxy, address };
        // The request with the address in it is one to another server for reqwest.
        let with_address = address.and_then(|address| server(&with_host(url, address)?));
        for server in [server(url), with_address].into_iter().flatten() {
            lock(&self.routes).insert(server, route.clone());
        }
    }

    /// The proxy that requests to `url` take.
    pub(super) fn proxy(&self, url: &Url) -> Option<Proxy> {
        lock(&self.routes).get(&server(url)?)?.proxy.clone()
    }

    /// What to request instead of `url` if the proxy gets the server's address: `url`
    /// with the address, and the `Host` header with the name.
    pub(super) fn for_proxy(&self, url: &Url) -> Option<(Url, HeaderValue)> {
        let address = lock(&self.routes).get(&server(url)?)?.address?;
        let port = url.port().map(|port| format!(":{port}"));
        let host = format!("{}{}", url.host_str()?, port.unwrap_or_default());
        Some((with_host(url, address)?, HeaderValue::from_str(&host).ok()?))
    }

    /// The setting for the fetch's HTTP client. A server that the check hasn't
    /// seen can't be reached at all.
    pub(super) fn client_proxy(self: &std::sync::Arc<Self>) -> reqwest::Proxy {
        let approved = self.clone();
        outbound_proxy::for_reqwest_with(move |url| {
            let route = server(url).and_then(|server| lock(&approved.routes).get(&server).cloned());
            match route {
                Some(route) => route.proxy.as_ref().map(outbound_proxy::address),
                None => Some(outbound_proxy::nowhere()),
            }
        })
    }
}
