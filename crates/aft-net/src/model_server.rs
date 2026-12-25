//! The way to a server that the person's settings name, such as one for embeddings
//! or reranking.
//!
//! Such a server often stands in the local network and has a name there. A request to
//! an `http://` address isn't encrypted, so a proxy could read the server's key and the
//! source code in it. That's why the name is looked up before a proxy gets the request.

use std::net::IpAddr;
use std::time::Duration;

use aft_base::outbound_proxy::{self, Proxy};
use aft_base::platform_tls;
use reqwest::blocking::Client;
use url::{Host, Url};

use crate::url_fetch::is_private_or_reserved_ip;
use crate::url_fetch::route::{look_up, proxy_may_resolve, LOOKUP_LIMIT_WITH_PROXY};
use crate::url_fetch::HostLookup;

/// Why a request isn't sent when a proxy is set and the name can't be looked up.
const NOT_LOOKED_UP: &str = "This computer can't look up {host}, so AFT can't check where this http:// address leads. Use https://, or add the host to NO_PROXY.";

/// The HTTP client for a request to `url`. Ask for each request, because the
/// network and its proxy can change.
///
/// Looking up a name can hold the thread, for at most `limit` and 3 seconds.
pub fn client(url: &Url, limit: Duration) -> Result<Client, String> {
    match proxy(url, limit)? {
        Some(_) => platform_tls::blocking_client(),
        None => platform_tls::direct_blocking_client(),
    }
}

/// The proxy that [`client`] takes for `url`, or `None` for a direct connection.
pub fn proxy(url: &Url, limit: Duration) -> Result<Option<Proxy>, String> {
    proxy_with(url, limit, None)
}

fn proxy_with(
    url: &Url,
    limit: Duration,
    lookup: Option<HostLookup>,
) -> Result<Option<Proxy>, String> {
    let Some(proxy) = outbound_proxy::for_url(url) else {
        return Ok(None);
    };
    // Through a tunnel the proxy gets nothing but the name.
    if url.scheme() != "http" {
        return Ok(Some(proxy));
    }
    let addresses: Vec<IpAddr> = match url.host() {
        Some(Host::Ipv4(ip)) => vec![ip.into()],
        Some(Host::Ipv6(ip)) => vec![ip.into()],
        Some(Host::Domain(name)) => match look_up(name, lookup, limit.min(LOOKUP_LIMIT_WITH_PROXY))
        {
            Some(Ok(addresses)) if !addresses.is_empty() => addresses,
            // Such a name only means something here, so the proxy can't help.
            _ if !proxy_may_resolve(name) => return Ok(None),
            _ => return Err(NOT_LOOKED_UP.replace("{host}", name)),
        },
        None => return Ok(Some(proxy)),
    };
    let is_local = addresses.into_iter().any(is_private_or_reserved_ip);
    Ok((!is_local).then_some(proxy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::test_proxy::alone;
    use std::io;
    use std::sync::Arc;

    const LIMIT: Duration = Duration::from_secs(1);

    #[test]
    fn a_server_with_a_private_address_is_reached_without_the_proxy() {
        if !alone(
            "model_server::tests::a_server_with_a_private_address_is_reached_without_the_proxy",
        ) {
            return;
        }
        std::env::set_var("ALL_PROXY", "http://proxy.test:8080");
        let names: HostLookup = Arc::new(|name| match name {
            "models.test" => Ok(vec![[203, 0, 113, 9].into()]),
            "gpu-box" => Ok(vec![[192, 168, 1, 5].into()]),
            "both.test" => Ok(vec![[203, 0, 113, 9].into(), [10, 0, 0, 5].into()]),
            "slow.test" => {
                std::thread::sleep(3 * LIMIT);
                Ok(vec![[10, 0, 0, 5].into()])
            }
            _ => Err(io::Error::other("unknown name")),
        });
        let takes_proxy = |url: &str| {
            proxy_with(&Url::parse(url).unwrap(), LIMIT, Some(names.clone()))
                .map(|proxy| proxy.is_some())
        };
        for url in [
            "http://gpu-box:8000/v1",
            "http://both.test/v1",
            "http://100.64.0.7:8000/v1",
            // Nobody but this network knows these names.
            "http://other-box:8000/v1",
            "http://models.internal/v1",
        ] {
            assert_eq!(takes_proxy(url), Ok(false), "{url}");
        }
        for url in [
            "http://models.test/v1",
            "https://models.test/v1",
            "https://unknown.test/v1",
        ] {
            assert_eq!(takes_proxy(url), Ok(true), "{url}");
        }
        for host in ["unknown.test", "slow.test"] {
            assert_eq!(
                takes_proxy(&format!("http://{host}/v1")).unwrap_err(),
                format!("This computer can't look up {host}, so AFT can't check where this http:// address leads. Use https://, or add the host to NO_PROXY.")
            );
        }
        std::env::set_var("NO_PROXY", "unknown.test");
        assert_eq!(takes_proxy("http://unknown.test/v1"), Ok(false));
    }

    /// `ip6-localhost` is this computer in the hosts file of Debian and Ubuntu.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_key_of_a_local_server_never_reaches_the_proxy() {
        use aft_base::test_proxy::{Behavior, TestProxy, REFUSES};
        if !alone("model_server::tests::the_key_of_a_local_server_never_reaches_the_proxy") {
            return;
        }
        let proxy = TestProxy::start(REFUSES);
        std::env::set_var("HTTP_PROXY", proxy.url());
        let send = |url: &str| {
            let url = Url::parse(url).unwrap();
            client(&url, LIMIT)
                .unwrap()
                .post(url)
                .bearer_auth("key-of-the-local-server")
                .body("fn source_code() {}")
                .send()
        };
        // Nothing listens there, and the port is nobody's by default.
        assert!(send("http://ip6-localhost:9/v1/embeddings").is_err());
        assert_eq!(proxy.connections(), 0);
        // The same client would use the proxy for a public server.
        let public = TestProxy::start(Behavior::Answer(
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ));
        std::env::set_var("HTTP_PROXY", public.url());
        assert!(send("http://203.0.113.9/v1/embeddings").is_ok());
        assert_eq!(public.connections(), 1);
    }
}
