//! TLS settings for AFT's own connections to the internet.
//!
//! They accept the built-in list of certificate authorities and, for an issuer
//! that list doesn't know, the computer's own list (see [`cortexkit_tls`]).
//! Never use them for signatures or for connections inside this computer:
//! whoever administers the computer can add to its list.

use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use tracing::field::{Field, Visit};
use tracing::span;
use tracing::subscriber::Interest;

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

/// Write what `cortexkit_tls` reports to AFT's log: that the computer's list
/// couldn't be read, or that it was needed. The crate reports through
/// `tracing`, which nothing else in AFT listens to. Call it once, where the
/// process sets up its logger.
pub(crate) fn log_certificate_events() {
    let _ = tracing::subscriber::set_global_default(CertificateEvents);
}

const EVENT_TARGET: &str = "cortexkit_tls";

/// Takes the events of `cortexkit_tls` and refuses those of every other crate,
/// so AFT's log doesn't fill up with their `tracing` output.
struct CertificateEvents;

impl tracing::Subscriber for CertificateEvents {
    fn register_callsite(&self, metadata: &'static tracing::Metadata<'static>) -> Interest {
        if self.enabled(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event()
            && *metadata.level() <= tracing::Level::INFO
            && metadata
                .target()
                .strip_prefix(EVENT_TARGET)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::INFO)
    }

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message::default();
        event.record(&mut message);
        if *event.metadata().level() == tracing::Level::INFO {
            crate::logging::emit_slog_info(EVENT_TARGET, message.0);
        } else {
            crate::logging::emit_slog_warn(EVENT_TARGET, message.0);
        }
    }

    // `enabled` refuses every span, so none of these is ever called for one.
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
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

    #[test]
    fn only_certificate_events_reach_the_log() {
        let ((), lines) = crate::logging::capture_log_lines(|| {
            tracing::subscriber::with_default(CertificateEvents, || {
                tracing::warn!(target: "cortexkit_tls::computer_list", "not read: {}", "why");
                tracing::info!(target: "cortexkit_tls", "used");
                tracing::debug!(target: "cortexkit_tls", "detail");
                tracing::error!(target: "cortexkit_tls_other", "another crate");
                tracing::error!(target: "ort", "another crate");
            });
        });
        assert_eq!(lines, ["WARN not read: why", "INFO used"]);
    }
}
