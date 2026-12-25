//! Whether a remote embedding backend can be reached.

use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use aft_base::outbound_proxy::{self, Proxy, ProxyError, ProxyKind};
use url::Url;

/// Longest one connect attempt may take. The probe runs on its own thread, so
/// this bounds how long a result takes to arrive, not how long any request
/// waits.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The same for the way through a proxy, which connects to the backend before
/// it answers. It's shorter than the time after which the caller reports a
/// probe as hanging, so the proxy's own failure is what gets reported.
const PROXY_TIMEOUT: Duration = Duration::from_secs(8);

/// One TCP connect to the backend's host and port, name resolution included,
/// or the same through the proxy that requests to the backend take.
/// Runs only on the probe thread. The errors are worded like those of the index
/// build, so the reader sees one vocabulary whichever side noticed first.
pub(super) fn probe_remote_backend(base_url: &str) -> Result<(), String> {
    let unreachable = |detail: String| {
        format!("embedding backend unreachable (connection refused or connect failure): {detail}")
    };
    let url = Url::parse(base_url).map_err(|error| format!("invalid base_url: {error}"))?;
    let host = url
        .host_str()
        .ok_or_else(|| "invalid base_url: no host".to_string())?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "invalid base_url: no port".to_string())?;
    if let Some(proxy) = aft_net::model_server::proxy(&url, PROXY_TIMEOUT).map_err(unreachable)? {
        return probe_through(&proxy, url.scheme(), &host, port)
            .map_err(|error| unreachable(error.to_string()));
    }
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| unreachable(format!("cannot resolve {host}: {error}")))?
        .collect::<Vec<_>>();
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(_) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(unreachable(match last_error {
        Some(error) => format!("tcp connect to {host}:{port} failed: {error}"),
        None => format!("{host} resolved to no address"),
    }))
}

fn probe_through(proxy: &Proxy, scheme: &str, host: &str, port: u16) -> Result<(), ProxyError> {
    // An HTTP proxy gets requests to http:// addresses without a tunnel and may
    // refuse one, and a tunnel through an https:// proxy needs TLS to it. Then only
    // the proxy itself is checked, and the first request finds out the rest.
    let only_the_proxy = match proxy.address().kind() {
        ProxyKind::Https => true,
        ProxyKind::Http => scheme == "http",
        _ => false,
    };
    if only_the_proxy {
        outbound_proxy::dial(proxy, Instant::now() + PROXY_TIMEOUT)
            .map(drop)
            .map_err(|error| ProxyError::not_reached(proxy, error))
    } else {
        outbound_proxy::open_tunnel(proxy, host, port, PROXY_TIMEOUT).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::probe_remote_backend;
    use aft_base::test_proxy::{alone, Behavior, TestProxy, REFUSES};

    #[test]
    fn a_backend_behind_a_proxy_is_probed_through_the_proxy() {
        if !alone("semantic_index::backend_probe::tests::a_backend_behind_a_proxy_is_probed_through_the_proxy")
        {
            return;
        }
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = TestProxy::start(Behavior::ConnectTo(backend.local_addr().unwrap()));
        std::env::set_var("ALL_PROXY", proxy.url_with_sign_in("name", "secret"));
        assert_eq!(probe_remote_backend("https://backend.test/v1"), Ok(()));
        assert_eq!(probe_remote_backend("http://203.0.113.9/v1"), Ok(()));
        assert_eq!(
            proxy.requests().first().map(String::as_str),
            Some("CONNECT backend.test:443 HTTP/1.1")
        );

        let refusing = TestProxy::start(REFUSES);
        std::env::set_var("ALL_PROXY", refusing.url_with_sign_in("name", "secret"));
        assert_eq!(
            probe_remote_backend("https://backend.test/v1").unwrap_err(),
            format!(
                "embedding backend unreachable (connection refused or connect failure): \
                 The proxy {} from the environment variables refused the connection to this server (403).",
                refusing.url()
            )
        );
    }
}
