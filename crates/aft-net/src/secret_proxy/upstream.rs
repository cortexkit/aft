//! The way from AFT's proxy to the real server: directly, or through the proxy that
//! the computer's network needs.
//!
//! The network's proxy only ever gets the server's name and port. The encrypted
//! connection starts behind it and ends at the server, whose certificate AFT checks,
//! so no request and no key is readable on the way.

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
                    Ok(Route::Through(proxy))
                }
            }
            // Behind such a proxy, the computer itself often can't resolve names.
            _ if may_resolve => Ok(Route::Through(proxy)),
            Ok(Err(error)) => Err(error),
            Ok(Ok(_)) => Err(io::ErrorKind::NotFound.into()),
            Err(_) => Err(io::ErrorKind::TimedOut.into()),
        }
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
