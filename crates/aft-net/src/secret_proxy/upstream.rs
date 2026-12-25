//! The way from AFT's proxy to the real server: directly, or through the proxy that
//! the computer's network needs.
//!
//! AFT gives the network's proxy only the server's name and port. The encrypted
//! connection starts behind it, and AFT checks the server's certificate. But AFT also
//! accepts the certificate authorities on the computer's own list. If a company has put
//! its authority there and its proxy opens encrypted connections to inspect them, that
//! proxy can read the requests and the keys in them.

use std::io;
use std::net::SocketAddr;

use aft_base::outbound_proxy::{self, Proxy, Tunnel};
use secret_rules::target::ConnectAuthority;
use tokio::net::TcpStream;

use super::{local_target_allowed, network_host, State};
use crate::url_fetch::is_private_or_reserved_ip;
use crate::url_fetch::route::{proxy_may_resolve, LOOKUP_LIMIT_WITH_PROXY};

pub(super) enum Route {
    /// To these addresses, which are checked. Never look the name up again: the
    /// second answer could be another one.
    Direct(Vec<SocketAddr>),
    Through(Proxy),
}

impl State {
    /// How to reach the server, or an error if it may not be reached.
    pub(super) async fn upstream_route(&self, authority: &ConnectAuthority) -> io::Result<Route> {
        let host = network_host(&authority.host).to_owned();
        let port = authority.port;
        let may_resolve = proxy_may_resolve(&host);
        // Reading the computer's settings can hold its thread for some seconds.
        let proxy =
            tokio::task::spawn_blocking(move || outbound_proxy::for_target("https", &host, port))
                .await
                .map_err(io::Error::other)?;
        let Some(proxy) = proxy else {
            let addresses = self.resolve_upstream(authority).await?;
            return self.checked(addresses).map(Route::Direct);
        };
        // A host inside the network is reached directly even with a proxy.
        let found =
            tokio::time::timeout(LOOKUP_LIMIT_WITH_PROXY, self.resolve_upstream(authority)).await;
        match found {
            Ok(Ok(addresses)) if !addresses.is_empty() => {
                let is_private = |address: &SocketAddr| is_private_or_reserved_ip(address.ip());
                if addresses.iter().any(is_private) {
                    self.checked(addresses).map(Route::Direct)
                } else {
                    self.through(proxy, port).await
                }
            }
            // Behind such a proxy, the computer itself often can't resolve names.
            _ if may_resolve => self.through(proxy, port).await,
            Ok(Err(error)) => Err(error),
            Ok(Ok(_)) => Err(io::ErrorKind::NotFound.into()),
            Err(_) => Err(io::ErrorKind::TimedOut.into()),
        }
    }

    /// The proxy finds the server's address, so AFT can't tell whether it's this
    /// computer. If the proxy runs here, any name can lead to a service that the
    /// command's sandbox closes, and only the port number is left to check.
    async fn through(&self, proxy: Proxy, port: u16) -> io::Result<Route> {
        if self.config.forbidden_loopback_ports.contains(&port) && runs_here(&proxy).await {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Route::Through(proxy))
    }

    async fn resolve_upstream(&self, authority: &ConnectAuthority) -> io::Result<Vec<SocketAddr>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(address) = self.test_upstream.lock().get(&authority.host).copied() {
            return Ok(vec![address]);
        }
        let host = network_host(&authority.host);
        let addresses = tokio::net::lookup_host((host, authority.port)).await?;
        Ok(addresses.collect())
    }

    /// Whether the command's sandbox closes this service on this computer. Other
    /// loopback services stay open: a command's calls to its own test server can
    /// go through the proxy too.
    fn sandbox_forbids(&self, address: SocketAddr) -> bool {
        // Connecting to the unspecified address reaches this computer as well.
        let ip = address.ip().to_canonical();
        (ip.is_loopback() || ip.is_unspecified())
            && self
                .config
                .forbidden_loopback_ports
                .contains(&address.port())
    }

    fn checked(&self, addresses: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
        if addresses
            .iter()
            .any(|address| self.sandbox_forbids(*address))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(any(test, feature = "test-support"))]
        if addresses.iter().all(|address| {
            self.test_upstream
                .lock()
                .values()
                .any(|test| test == address)
        }) {
            return Ok(addresses);
        }
        let allowed = |address: &SocketAddr| local_target_allowed(address.ip());
        if self.local.is_some() && (addresses.is_empty() || !addresses.iter().all(allowed)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(addresses)
    }

    /// Opens the connection to the server. TLS on it is the caller's.
    pub(super) async fn upstream_socket(
        &self,
        authority: &ConnectAuthority,
    ) -> io::Result<Box<dyn Tunnel>> {
        match self.upstream_route(authority).await? {
            Route::Direct(addresses) => {
                Ok(Box::new(TcpStream::connect(addresses.as_slice()).await?))
            }
            Route::Through(proxy) => {
                let host = network_host(&authority.host).to_owned();
                let limit = self.idle_timeout();
                outbound_proxy::open_tunnel_async(proxy, host, authority.port, limit)
                    .await
                    .map_err(io::Error::other)
            }
        }
    }
}

/// Whether the proxy may be on this computer. A name that can't be found counts too.
async fn runs_here(proxy: &Proxy) -> bool {
    let place = (proxy.address().host(), proxy.address().port());
    let Ok(mut addresses) = tokio::net::lookup_host(place).await else {
        return true;
    };
    addresses.any(|address| {
        let ip = address.ip().to_canonical();
        // Only an address of this computer can be bound.
        ip.is_loopback() || ip.is_unspecified() || std::net::UdpSocket::bind((ip, 0)).is_ok()
    })
}
