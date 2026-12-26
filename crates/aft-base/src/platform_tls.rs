//! TLS settings for AFT's own connections to the internet.
//!
//! They accept the built-in list of certificate authorities and, for an issuer
//! that list doesn't know, the computer's own list (see [`cortexkit_tls`]).
//! Never use them for signatures or for connections inside this computer:
//! whoever administers the computer can add to its list.

use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;

static CLIENT_CONFIG: OnceLock<Result<ClientConfig, String>> = OnceLock::new();

pub fn install_default_provider() {
    // Library callers and test processes may not have run aft's main. Select
    // AWS-LC explicitly even when another dependency also enables ring.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Return the process-wide TLS settings for connections to the internet.
///
/// Building them reads nothing from the computer. Its certificate list is read
/// at most once a minute, on a thread of its own, and only when a server's
/// issuer isn't on the built-in list. That handshake waits up to 3 seconds for
/// it, so don't run one while holding a lock or on a thread that others need.
pub fn client_config() -> Result<ClientConfig, String> {
    CLIENT_CONFIG
        .get_or_init(|| {
            // reqwest looks up the process default for clients built elsewhere.
            install_default_provider();
            cortexkit_tls::client_config(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .map_err(|error| format!("failed to create TLS settings: {error}"))
        })
        .clone()
}

type SharedClient = OnceLock<Result<reqwest::blocking::Client, String>>;

/// Share reqwest's blocking runtime across roots. Deadlines belong to requests,
/// not clients, so one root's budget cannot change another root's connection pool.
pub fn blocking_client() -> Result<reqwest::blocking::Client, String> {
    static CLIENT: SharedClient = OnceLock::new();
    shared_client(&CLIENT, |builder| {
        builder.proxy(crate::outbound_proxy::for_reqwest())
    })
}

/// [`blocking_client`] for a server that is known to be on this computer or in
/// the local network. It never takes a proxy.
pub fn direct_blocking_client() -> Result<reqwest::blocking::Client, String> {
    static CLIENT: SharedClient = OnceLock::new();
    shared_client(&CLIENT, reqwest::blocking::ClientBuilder::no_proxy)
}

fn shared_client(
    client: &SharedClient,
    set_proxy: fn(reqwest::blocking::ClientBuilder) -> reqwest::blocking::ClientBuilder,
) -> Result<reqwest::blocking::Client, String> {
    client
        .get_or_init(|| {
            let builder = reqwest::blocking::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .use_preconfigured_tls(client_config()?);
            set_proxy(builder)
                .build()
                .map_err(|error| format!("failed to configure HTTP client: {error}"))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn outbound_tls_prefers_hybrid_with_x25519_fallback() {
        let config = client_config().expect("outbound TLS config");
        let groups = &config.crypto_provider().kx_groups;
        assert_eq!(groups[0].name(), NamedGroup::X25519MLKEM768);
        assert!(groups
            .iter()
            .any(|group| group.name() == NamedGroup::X25519));
    }
}
