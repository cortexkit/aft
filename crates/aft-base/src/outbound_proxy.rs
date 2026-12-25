//! The proxy for AFT's own connections to the internet.
//!
//! [`cortexkit_tls::proxy`] decides which proxy a connection takes: the one from the
//! environment, then the one from the network settings of macOS or Windows. This
//! computer and private addresses always go direct. This module fits that choice to
//! the two ways AFT connects: `reqwest` clients, and sockets of its own.
//!
//! If the proxy fails, the connection fails. Never add a direct attempt after it:
//! that would send traffic past what the network's owner has set.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use cortexkit_tls::proxy::{for_target, Proxy, ProxyError, ProxyKind, ProxySource};
pub use cortexkit_tls::{fault, Fault};
use tokio::io::{AsyncRead, AsyncWrite};
use url::Url;

/// Leads nowhere: no name server knows a name that ends in `.invalid`.
const UNUSABLE: &str = "http://unusable-proxy-setting.invalid:80";

/// The proxy for `url`, or `None` for a direct connection.
///
/// macOS's and Windows's settings are read again after 30 seconds. That can hold the
/// calling thread for up to 3 seconds if the system doesn't answer.
pub fn for_url(url: &Url) -> Option<Proxy> {
    for_target(url.scheme(), url.host_str()?, url.port_or_known_default()?)
}

/// The proxy setting for a `reqwest` client. The client asks it again for each new
/// connection, so a change of the computer's settings counts without a restart.
///
/// It also turns off `reqwest`'s own reading of the environment, which would send
/// connections to this computer through `HTTP_PROXY`.
pub fn for_reqwest() -> reqwest::Proxy {
    for_reqwest_with(|url| for_url(url).as_ref().map(address))
}

/// [`for_reqwest`] with another choice. `choose` returns what [`address`] or
/// [`nowhere`] gives, or `None` for a direct connection.
pub fn for_reqwest_with(
    choose: impl Fn(&Url) -> Option<Url> + Send + Sync + 'static,
) -> reqwest::Proxy {
    reqwest::Proxy::custom(move |url| choose(url))
}

/// The proxy's address for `reqwest`, **with name and password**. Never log it.
///
/// `reqwest` connects directly if it can't read the address, and says nothing. So such
/// an address is replaced by one that leads nowhere, and the connection fails.
pub fn address(proxy: &Proxy) -> Url {
    Url::parse(&proxy.url()).unwrap_or_else(|_| nowhere())
}

/// A proxy address that makes the connection fail.
pub fn nowhere() -> Url {
    Url::parse(UNUSABLE).expect("a valid constant address")
}

/// The sentence for people when `error` means that the proxy for `target` didn't
/// answer or can't be used. It names the proxy without name and password.
pub fn unreachable_sentence(error: &reqwest::Error, target: &Url, proxy: &Proxy) -> Option<String> {
    // An http:// address goes to an HTTP proxy without a tunnel. So a failed
    // connection there is always the one to the proxy.
    let forwarded = target.scheme() == "http"
        && matches!(proxy.address().kind(), ProxyKind::Http | ProxyKind::Https);
    match fault(error) {
        Fault::ProxyUnreachable => {}
        Fault::Other if forwarded && error.is_connect() => {}
        _ => return None,
    }
    let cause = io::ErrorKind::NotConnected.into();
    Some(ProxyError::not_reached(proxy, cause).to_string())
}

/// Opens a connection to `host:port` through an HTTP or SOCKS5 proxy. The proxy
/// resolves the name. Everything together ends after `limit`, except that finding the
/// proxy's own address takes as long as the system needs.
///
/// Only the server's name and port are sent to the proxy. Put TLS over the stream
/// before anything that the proxy mustn't see.
pub fn open_tunnel(
    proxy: &Proxy,
    host: &str,
    port: u16,
    limit: Duration,
) -> Result<TcpStream, ProxyError> {
    let not_reached = |error| ProxyError::not_reached(proxy, error);
    let deadline = Instant::now() + limit;
    let stream = dial(proxy, deadline).map_err(not_reached)?;
    let mut limited = UntilDeadline {
        stream: &stream,
        deadline,
    };
    cortexkit_tls::proxy::connect_over(&mut limited, proxy, host, port)?;
    stream
        .set_read_timeout(None)
        .and_then(|()| stream.set_write_timeout(None))
        .map_err(not_reached)?;
    Ok(stream)
}

/// A stream that fails once the deadline has passed. A socket's own timeout starts
/// again with every byte, so a proxy that sends one now and then would never end it.
struct UntilDeadline<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for UntilDeadline<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(time_left(self.deadline)?))?;
        self.stream.read(buffer)
    }
}

impl Write for UntilDeadline<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(time_left(self.deadline)?))?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Opens a TCP connection to the proxy itself.
pub fn dial(proxy: &Proxy, deadline: Instant) -> io::Result<TcpStream> {
    let address = proxy.address();
    let mut last = io::ErrorKind::NotFound.into();
    for address in (address.host(), address.port()).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, time_left(deadline)?) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(left)
}

/// A stream that leads to the server, through the proxy.
pub trait Tunnel: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Tunnel for T {}

/// [`open_tunnel`] for Tokio. It can also use an `https://` proxy from the
/// environment.
pub async fn open_tunnel_async(
    proxy: Proxy,
    host: String,
    port: u16,
    limit: Duration,
) -> Result<Box<dyn Tunnel>, ProxyError> {
    // The crate can put TLS on the connection to the proxy only in a function that
    // chooses the proxy again, and that would connect directly if the computer's
    // settings had changed meanwhile. AFT doesn't change its environment, so for a
    // proxy from there the second choice is the same.
    if proxy.address().kind() == ProxyKind::Https && proxy.source() == ProxySource::Variables {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let stream = cortexkit_tls::proxy::ConnectOptions::new()
            .deadline(Instant::now() + limit)
            .proxy_tls(provider)
            .connect("https", &host, port)
            .await?;
        return Ok(Box::new(stream));
    }
    let failed = proxy.clone();
    let not_reached = move |error| ProxyError::not_reached(&failed, error);
    let stream = tokio::task::spawn_blocking(move || open_tunnel(&proxy, &host, port, limit))
        .await
        .map_err(|error| not_reached(io::Error::other(error)))??;
    let stream = stream
        .set_nonblocking(true)
        .and_then(|()| tokio::net::TcpStream::from_std(stream))
        .map_err(not_reached)?;
    Ok(Box::new(stream))
}

#[cfg(test)]
#[path = "outbound_proxy_tests.rs"]
mod tests;
