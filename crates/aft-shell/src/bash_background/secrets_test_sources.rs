//! Test stand-ins for what the daemon and the network supply to a local-secret
//! call, so a test can run a real bash command through the production launch path.

use crate::local_secret::approval::{Consent, CredentialHelper};
use crate::secret::vault::SecretUseTransport;
use std::cell::RefCell;
use std::net::SocketAddr;
use std::sync::Arc;

#[cfg(target_os = "macos")]
pub use crate::local_secret::trusted_binary::with_git_caller_fixture;

/// Replaces the approval route, vault, credential helper and remote HTTPS host.
/// Executable trust, Job membership, listeners and sandbox policy stay real.
#[derive(Clone)]
pub struct TestSources {
    pub consent: Arc<dyn Consent>,
    pub vault: Arc<dyn SecretUseTransport>,
    pub helper: Option<Arc<dyn CredentialHelper>>,
    pub lost: tokio::sync::watch::Receiver<bool>,
    pub https: Option<TestHttps>,
}

/// A test server the proxy reaches under `host`, trusted only through `tls`.
#[derive(Clone)]
pub struct TestHttps {
    pub host: String,
    pub address: SocketAddr,
    pub tls: rustls::ClientConfig,
}

thread_local! {
    static SOURCES: RefCell<Option<TestSources>> = const { RefCell::new(None) };
}

pub(super) fn current() -> Option<TestSources> {
    SOURCES.with(|slot| slot.borrow().clone())
}

pub fn with_sources<R>(sources: TestSources, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<TestSources>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SOURCES.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(SOURCES.with(|slot| slot.replace(Some(sources))));
    run()
}
