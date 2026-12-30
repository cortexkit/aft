//! A command-private CONNECT proxy. The launcher supplies only scanned, resolved
//! labels and arms the new command session before releasing the child. The job
//! owner retains the handle and reports process-tree end or the end of the
//! configured lifetime SecretScope, either of which stops the proxy.
//! The armed leader's start time pins its generation. Loss or replacement of
//! that leader also stops the proxy, even if orphaned descendants remain.
//! Each proxy admits at most 16 connections and 32 in-flight requests/streams.
//! Sockets have a 30-second activity-based idle timeout (also the TCP connect
//! deadline). Response coding depth is at most four. At most 32 label/key
//! matcher sets and 4096 bytes per material value are accepted; old matchers
//! are never evicted to make room. JSON input remains capped at 1 MiB and grows
//! only as body bytes arrive. Limits refuse new work rather than weaken scrub.
//! On an approved target, a header placeholder whose label was not granted at
//! launch refuses by label and host without fetching material. It is not added
//! to the command's substitution set.
//! If the vault has no key for a granted label, a placeholder in a header or
//! the request target refuses the request. One that stands only in an inspected
//! JSON body goes out as plain text. Both are named in the command's result.
//! A tunnel to another port than 443 is opened only if the vault says that a
//! key of the command may go to that host and port (see `ports`). Every other
//! one is passed on unread. Plain HTTP is refused on every port.
//!
//! # Memory boundary
//!
//! Vault material, matcher patterns, overlap windows, and all proxy-created
//! material-bearing request staging use zeroizing owners. This includes the Bytes owners behind
//! substituted header values, query-bearing URIs, and JSON bodies. The rules
//! evaluator plans locations with public dummy bytes, never real material.
//!
//! Third-party codec buffers are outside that ownership guarantee: rustls owns
//! TLS plaintext/record buffers; h2 owns HTTP/2 stream and HPACK buffers; Hyper
//! owns its HTTP/1 encoder write buffer; async-compression and its codec crates
//! own decompression workspaces. These codecs allocate and manage their own
//! buffers rather than accepting AFT's zeroizing owners. The proxy does not
//! persist or log any of them, or format key-bearing requests or responses with
//! `Debug` or `Display`. Zeroization is defence in depth in the daemon, not a claim
//! that third-party protocol implementations erase every transient copy.
//!
//! # What the response scrub does not catch
//!
//! Responses are scrubbed as a stream with `Scrubber::push` and `finish`, held
//! back by a fixed window of `6k - 1` bytes for the longest installed key of
//! `k` bytes. Unlike a placeholder URL fetch, the proxy runs no residual check
//! over the finished response. A covered server, one this command was allowed
//! to send the key to, can therefore make these reach the command's stdout:
//!
//! - Base64 of a key split by spaces, tabs or line breaks whose span, from the
//!   first to the last character of the spelling, is longer than six times the
//!   longest key, when a read boundary falls inside that span. Shorter split
//!   spellings, and every other spelling in the scrubber's families (raw,
//!   `%XX`, form, JSON escapes, hex, contiguous base64), are always caught.
//! - Every spelling outside those families, in any chunking: nested
//!   percent-encoding (`%2530%2531...`), HTML character references, base64
//!   separated by vertical tab, form feed or punctuation (`MDEy.MzQ1...`),
//!   Markdown escapes, and a key split across markup.
//!
//! This is accepted: that server already holds the key, and catching these in
//! a stream would need a holdback with no bound, since such a spelling has no
//! length limit. The command must not get to ask for such a spelling, though:
//! `request_headers` takes out the headers that do, and a partial response is
//! refused once the command holds a key.

mod audit;
#[cfg(unix)]
mod continuity;
mod diagnostics;
mod git;
mod git_request;
#[cfg(unix)]
mod handover;
mod limits;
mod local;
mod peer;
mod ports;
mod request;
mod request_headers;
mod response;
mod shared_socket;
pub(crate) mod unfilled;
mod upstream;
mod websocket;
#[cfg(windows)]
pub mod windows_roots;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use parking_lot::Mutex;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use secret_rules::scrub::{MatcherSet, Scrubber};
use secret_rules::target::ConnectAuthority;
use tokio::net::TcpListener;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::secret::vault::SecretVault;
use crate::secret::SecretScope;

pub(crate) type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

/// Constant agent-visible wording; labels and hosts are appended as data.
pub const PROXY_REFUSAL: &str = "Secret proxy refused the request";

pub struct ProxyConfig {
    pub vault: Arc<dyn SecretVault>,
    pub authorization_scope: SecretScope,
    pub lifetime_scope: SecretScope,
    pub scanned_labels: Vec<String>,
    pub consent_context: Option<(std::path::PathBuf, String)>,
    /// Ports on this computer that the command's sandbox forbids. The proxy
    /// runs outside the sandbox, so it has to refuse them itself.
    pub forbidden_loopback_ports: Vec<u16>,
    #[cfg(any(test, feature = "test-support"))]
    pub test_https_port: Option<u16>,
    #[cfg(any(test, feature = "test-support"))]
    pub approval_clock: Option<Arc<dyn crate::secret::requests::ApprovalClock>>,
    pub origin: String,
}

impl ProxyConfig {
    // Cargo feature unification can change test-only fields; keep the constructor signature fixed.
    pub fn new(
        vault: Arc<dyn SecretVault>,
        authorization_scope: SecretScope,
        lifetime_scope: SecretScope,
        scanned_labels: Vec<String>,
        consent_context: Option<(std::path::PathBuf, String)>,
        test_https_port: Option<u16>,
        origin: String,
    ) -> Self {
        #[cfg(not(any(test, feature = "test-support")))]
        let _ = test_https_port;
        Self {
            vault,
            authorization_scope,
            lifetime_scope,
            scanned_labels,
            consent_context,
            forbidden_loopback_ports: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            test_https_port,
            #[cfg(any(test, feature = "test-support"))]
            approval_clock: None,
            origin,
        }
    }
}
#[cfg(unix)]
pub use continuity::{Continuity, CredentialSelector, DispatchJournal, DispatchUse};
pub use git::GitApproval;
pub use local::{GitPeer, LocalDelivery};

/// Errors contain no transport diagnostics, URLs, credentials or vault text:
/// `Initialization` only names the step that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyError {
    UnsupportedPlatform,
    InvalidRules,
    Initialization(&'static str),
    InvalidSession,
    Stopped,
}

#[rustfmt::skip]
aft_base::test_support_visibility! {

/// This protection is process-wide and intentionally irreversible. Resolution
/// adapters can transiently receive material, so every proxy owner must prevent
/// core dumps before starting a secret runtime.
pub fn protect_secret_process() -> Result<(), ProxyError> {
    // Test builds harden for real only inside the isolated child processes the
    // audit tests spawn. In a shared test process the change would outlive the
    // test that made it: on Linux a non-dumpable process can no longer read its
    // own /proc/self/io, which breaks unrelated tests that run afterwards.
    #[cfg(any(test, feature = "test-support"))]
    {
        test_hardening::mark();
        if std::env::var_os(test_hardening::REAL_ENV).is_none() {
            return Ok(());
        }
    }
    #[cfg(unix)]
    {
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } != 0 {
            return Err(ProxyError::Initialization("core dump limit"));
        }
        #[cfg(target_os = "linux")]
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(ProxyError::Initialization("memory protection"));
        }
    }
    Ok(())
}
}

pub(crate) struct State {
    approvals: crate::secret::requests::RequestSecrets,
    config: ProxyConfig,
    local: Option<LocalDelivery>,
    session: AtomicI32,
    session_birth: std::sync::atomic::AtomicU64,
    stopped: Arc<AtomicBool>,
    token: Zeroizing<String>,
    expected_auth: Zeroizing<Vec<u8>>,
    ca: rcgen::Certificate,
    ca_key: Mutex<Option<KeyPair>>,
    upstream: rustls::ClientConfig,
    material_gate: Mutex<()>,
    connections: Arc<tokio::sync::Semaphore>,
    requests: Arc<tokio::sync::Semaphore>,
    // Keep each installed key as an exact-byte matcher for response scrubbers.
    // Rotation adds a matcher instead of replacing earlier key values.
    // Retain these zeroizing patterns until the command ends solely to scrub
    // echoed keys; they never authorize or supply another upstream request.
    patterns: Mutex<Vec<(String, Zeroizing<Vec<u8>>)>>,
    unfilled: Mutex<unfilled::Unfilled>,
    ports: ports::KnownPorts,
    #[cfg(unix)]
    continuity: std::sync::OnceLock<Continuity>,
    #[cfg(any(test, feature = "test-support"))]
    headers_sensitive: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    test_identity_generation: std::sync::atomic::AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    test_idle_timeout_ms: std::sync::atomic::AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    test_upstream: Mutex<std::collections::HashMap<String, SocketAddr>>,
    #[cfg(any(test, feature = "test-support"))]
    test_refusals: Mutex<Vec<String>>,
    #[cfg(any(test, feature = "test-support"))]
    test_fills: Mutex<Vec<String>>,
    #[cfg(test)]
    test_git_peers: Mutex<Vec<GitPeer>>,
    #[cfg(all(test, unix))]
    test_accept_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl State {
    fn is_https_port(&self, port: u16) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.config.test_https_port == Some(port) {
            return true;
        }
        port == 443
    }
    fn idle_timeout(&self) -> Duration {
        #[cfg(any(test, feature = "test-support"))]
        {
            let ms = self.test_idle_timeout_ms.load(Ordering::Acquire);
            if ms != 0 {
                return Duration::from_millis(ms);
            }
        }
        limits::IDLE
    }
    fn generation_valid(&self) -> bool {
        if let Some(local) = &self.local {
            return local.generation_valid();
        }
        let pid = self.session.load(Ordering::Acquire);
        if pid <= 0 {
            return false;
        }
        let current = peer::process_start_time(pid);
        #[cfg(any(test, feature = "test-support"))]
        let current = {
            let changed = self.test_identity_generation.load(Ordering::Acquire);
            if changed != 0 {
                Some(changed)
            } else {
                current
            }
        };
        current.is_some_and(|birth| birth == self.session_birth.load(Ordering::Acquire))
    }

    fn mark_stopped(&self) {
        // Latch cancellation before waiting for a synchronous vault callback.
        // Its return must not authorize dispatch just because stop is waiting.
        self.stopped.store(true, Ordering::Release);
        let _gate = self.material_gate.lock();
    }

    fn matcher(&self, label: &str, value: &[u8]) -> Result<MatcherSet, ()> {
        if self.local.is_some() {
            MatcherSet::local_with_limit(label, value, limits::BASIC_PAYLOAD_BYTES)
        } else {
            MatcherSet::new(label, value)
        }
        .map_err(|_| ())
    }

    /// Whether the command has received a key, so that a server can show it one.
    fn holds_a_key(&self) -> bool {
        !self.patterns.lock().is_empty()
    }

    fn scrubber(&self) -> Result<Scrubber, ()> {
        let patterns = self.patterns.lock();
        let sets = patterns
            .iter()
            .map(|(label, key)| self.matcher(label, key))
            .collect::<Result<Vec<_>, _>>()?;
        Scrubber::new(sets).map_err(|_| ())
    }

    fn refresh(&self, scrubber: &mut Scrubber) -> Result<(), ()> {
        let patterns = self.patterns.lock();
        for (label, key) in &patterns[scrubber.matcher_count()..] {
            scrubber
                .install(self.matcher(label, key)?)
                .map_err(|_| ())?;
        }
        Ok(())
    }

    fn install(&self, label: &str, key: &[u8]) -> Result<(), ()> {
        self.install_mask(label, key, limits::MATERIAL_BYTES)
    }

    fn install_basic_payload(&self, label: &str, payload: &[u8]) -> Result<(), ()> {
        if self.local.is_none() {
            return Err(());
        }
        self.install_mask(label, payload, limits::BASIC_PAYLOAD_BYTES)
    }

    fn install_mask(&self, label: &str, key: &[u8], maximum: usize) -> Result<(), ()> {
        if key.len() > maximum {
            return Err(());
        }
        let mut patterns = self.patterns.lock();
        if self.stopped.load(Ordering::Acquire) {
            return Err(());
        }
        if patterns
            .iter()
            .any(|(l, k)| l == label && k.as_slice() == key)
        {
            return Ok(());
        }
        if patterns.len() >= limits::MATCHERS {
            return Err(());
        }
        let mut sets = patterns
            .iter()
            .map(|(l, k)| self.matcher(l, k))
            .collect::<Result<Vec<_>, _>>()?;
        sets.push(self.matcher(label, key)?);
        Scrubber::new(sets).map_err(|_| ())?;
        patterns.push((label.to_owned(), Zeroizing::new(key.to_vec())));
        Ok(())
    }

    fn scrub(&self, bytes: &[u8]) -> Result<Vec<u8>, ()> {
        let mut scrubber = self.scrubber()?;
        let mut out = scrubber.push(bytes);
        out.extend(scrubber.finish());
        Ok(out)
    }

    fn tls_for(&self, host: &str) -> Result<rustls::ServerConfig, ()> {
        let host = network_host(host);
        let key = KeyPair::generate().map_err(|_| ())?;
        // Distinct issuer/leaf names and an issuing-key identifier keep clients
        // from treating the leaf as self-issued or choosing another bundle CA.
        let mut params = CertificateParams::new(vec![host.to_owned()]).map_err(|_| ())?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, host);
        params.use_authority_key_identifier_extension = true;
        let signer = self.ca_key.lock();
        let cert = params
            .signed_by(&key, &self.ca, signer.as_ref().ok_or(())?)
            .map_err(|_| ())?;
        let der = Zeroizing::new(key.serialize_der());
        let private_key = rustls::pki_types::PrivatePkcs8KeyDer::from(der.to_vec()).into();
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], private_key)
            .map_err(|_| ())?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(config)
    }
}

/// Dropping or stopping the handle closes the listener and all connections.
/// Keep it in the background job, not in the launching tool call's stack frame.
pub struct SecretProxy {
    address: SocketAddr,
    ca_pem: String,
    state: Arc<State>,
    stop: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(unix)]
    listener_copy: Arc<Mutex<Option<std::net::TcpListener>>>,
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct TestObservation(Arc<State>);

#[cfg(any(test, feature = "test-support"))]
impl TestObservation {
    pub fn refusals(&self) -> Vec<String> {
        self.0.test_refusals.lock().clone()
    }

    pub fn omits_proxy_credential(&self, line: &str) -> bool {
        !line.contains(self.0.token.as_str())
    }
}

impl SecretProxy {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn start_local_for_test(
        config: ProxyConfig,
        upstream: rustls::ClientConfig,
        local: LocalDelivery,
    ) -> Result<Self, ProxyError> {
        Self::start_mode(config, upstream, Some(local))
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_upstream(&self, host: &str, address: SocketAddr) -> TestObservation {
        self.state.test_upstream.lock().insert(host.into(), address);
        TestObservation(self.state.clone())
    }
    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub fn start_for_test(
        config: ProxyConfig,
        upstream: rustls::ClientConfig,
    ) -> Result<Self, ProxyError> {
        Self::start_with_tls(config, upstream)
    }

    pub fn start(config: ProxyConfig) -> Result<Self, ProxyError> {
        protect_secret_process()?;
        let upstream = aft_base::platform_tls::client_config()
            .map_err(|_| ProxyError::Initialization("TLS settings"))?;
        Self::start_with_tls(config, upstream)
    }

    pub fn start_local(config: ProxyConfig, local: LocalDelivery) -> Result<Self, ProxyError> {
        protect_secret_process()?;
        let upstream = aft_base::platform_tls::client_config()
            .map_err(|_| ProxyError::Initialization("TLS settings"))?;
        Self::start_mode(config, upstream, Some(local))
    }

    fn start_with_tls(
        config: ProxyConfig,
        upstream: rustls::ClientConfig,
    ) -> Result<Self, ProxyError> {
        Self::start_mode(config, upstream, None)
    }

    fn start_mode(
        config: ProxyConfig,
        upstream: rustls::ClientConfig,
        local: Option<LocalDelivery>,
    ) -> Result<Self, ProxyError> {
        Self::start_bound(config, upstream, local, None)
    }

    fn start_bound(
        config: ProxyConfig,
        upstream: rustls::ClientConfig,
        local: Option<LocalDelivery>,
        restored: Option<BoundProxy>,
    ) -> Result<Self, ProxyError> {
        protect_secret_process()?;
        if !cfg!(any(target_os = "linux", target_os = "macos"))
            && !(cfg!(windows) && local.is_some())
        {
            return Err(ProxyError::UnsupportedPlatform);
        }
        let scanned: BTreeSet<_> = config.scanned_labels.iter().collect();
        if (local.is_none() && scanned.is_empty())
            || (local.is_some() && !scanned.is_empty())
            || scanned.len() != config.scanned_labels.len()
            || scanned
                .iter()
                .any(|label| !secret_rules::placeholder::is_label(label))
        {
            return Err(ProxyError::InvalidRules);
        }
        aft_base::platform_tls::install_default_provider();
        let bound = match restored {
            Some(bound) => bound,
            None => BoundProxy::fresh()?,
        };
        #[cfg(unix)]
        let continuity = bound.continuity;
        let BoundProxy {
            listener,
            ca,
            ca_key,
            ca_pem,
            token,
            leader,
            ..
        } = bound;
        let expected_auth = basic_credentials(&token)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let cancelled = stopped.clone();
        let approvals = crate::secret::requests::RequestSecrets::new(
            config.vault.clone(),
            config.authorization_scope.clone(),
            config.consent_context.clone(),
        )
        .with_request_cancellation(move || cancelled.load(Ordering::Acquire));
        #[cfg(any(test, feature = "test-support"))]
        let approvals = approvals.with_clock(config.approval_clock.clone());
        let state = Arc::new(State {
            approvals,
            config,
            local,
            session: AtomicI32::new(0),
            session_birth: std::sync::atomic::AtomicU64::new(0),
            stopped,
            token,
            expected_auth,
            ca,
            ca_key: Mutex::new(Some(ca_key)),
            upstream,
            material_gate: Mutex::new(()),
            connections: Arc::new(tokio::sync::Semaphore::new(limits::CONNECTIONS)),
            requests: Arc::new(tokio::sync::Semaphore::new(limits::REQUESTS)),
            patterns: Mutex::new(Vec::new()),
            unfilled: Mutex::default(),
            ports: ports::KnownPorts::default(),
            #[cfg(unix)]
            continuity: continuity.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from),
            #[cfg(any(test, feature = "test-support"))]
            headers_sensitive: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            test_identity_generation: std::sync::atomic::AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            test_idle_timeout_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            test_upstream: Mutex::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_refusals: Mutex::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_fills: Mutex::default(),
            #[cfg(test)]
            test_git_peers: Mutex::default(),
            #[cfg(all(test, unix))]
            test_accept_gate: Mutex::default(),
        });
        if let Some((pid, start)) = leader {
            if peer::process_start_time(pid) != Some(start) || !peer::is_session_leader(pid) {
                return Err(ProxyError::InvalidSession);
            }
            if let Some(local) = &state.local {
                local.arm(u32::try_from(pid).map_err(|_| ProxyError::InvalidSession)?)?;
                if local
                    .call_session()
                    .is_none_or(|session| session.leader().start_time != start)
                {
                    return Err(ProxyError::InvalidSession);
                }
            } else {
                state.session_birth.store(start, Ordering::Release);
                state.session.store(pid, Ordering::Release);
            }
        }
        listener
            .set_nonblocking(true)
            .map_err(|_| ProxyError::Initialization("local port settings"))?;
        let address = listener
            .local_addr()
            .map_err(|_| ProxyError::Initialization("local port address"))?;
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        #[cfg(any(test, feature = "test-support"))]
        runtime.on_thread_start(aft_base::logging::capture_follower());
        let runtime = runtime
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| ProxyError::Initialization("worker threads"))?;
        let (stop, receiver) = watch::channel(false);
        let shared = state.clone();
        // A duplicate is optional: descriptor exhaustion must not change the
        // decision to start the command or its original proxy.
        #[cfg(unix)]
        let listener_copy = Arc::new(Mutex::new(listener.try_clone().ok()));
        #[cfg(unix)]
        let worker_copy = listener_copy.clone();
        let thread = std::thread::Builder::new()
            .name("secret-proxy".into())
            .spawn(move || {
                runtime.block_on(serve(listener, shared.clone(), receiver));
                #[cfg(unix)]
                worker_copy.lock().take();
                shared.mark_stopped();
                runtime.shutdown_timeout(Duration::from_secs(1));
                shared.forget_keys();
                if let Some(local) = &shared.local {
                    if let Ok(mut operations) = local.operations.try_lock() {
                        operations.clear();
                    }
                }
            })
            .map_err(|_| ProxyError::Initialization("proxy thread"))?;
        Ok(Self {
            address,
            ca_pem,
            state,
            stop,
            thread: Some(thread),
            #[cfg(unix)]
            listener_copy,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn local_call_session(&self) -> Option<crate::local_secret::caller::CallSession> {
        self.state.local.as_ref()?.call_session()
    }

    /// Whether a request through this proxy is waiting for a saved-key card.
    pub fn has_open_saved_key_card(&self) -> bool {
        self.state.approvals.waiting() != 0
    }

    pub fn approval_status(&self) -> Vec<String> {
        let mut status = self
            .state
            .approvals
            .status()
            .into_iter()
            .filter_map(|line| {
                self.state
                    .scrub(line.as_bytes())
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
            })
            .collect::<Vec<_>>();
        if let Some(local) = &self.state.local {
            status.extend(local.status());
        }
        status
    }

    /// AFT's lines about saved keys that this command's requests named and
    /// didn't get, for the end of its result. They stay available after `stop`.
    pub fn saved_key_lines(&self) -> Vec<String> {
        self.state.unfilled_lines()
    }

    /// Exec-time only: never persist the returned credential with a task request.
    pub fn proxy_url(&self) -> Zeroizing<String> {
        let address = self.address.to_string();
        let mut url = Zeroizing::new(String::with_capacity(
            9 + self.state.token.len() + LOGIN_PASSWORD.len() + address.len(),
        ));
        url.push_str("http://");
        url.push_str(&self.state.token);
        url.push(':');
        url.push_str(LOGIN_PASSWORD);
        url.push('@');
        url.push_str(&address);
        url
    }

    /// Public CA certificate only; the signer stays in daemon memory.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// Arm only a newly created session leader, while the child is held at its
    /// exec barrier. Connections handled while no session is armed are refused.
    pub fn arm_command(&self, pid: u32) -> Result<(), ProxyError> {
        if let Some(local) = &self.state.local {
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ProxyError::Stopped);
            }
            return local.arm(pid);
        }
        let pid = i32::try_from(pid).map_err(|_| ProxyError::InvalidSession)?;
        let _gate = self.state.material_gate.lock();
        if self.state.stopped.load(Ordering::Acquire) {
            return Err(ProxyError::Stopped);
        }
        if !peer::is_session_leader(pid) || self.state.session.load(Ordering::Acquire) != 0 {
            return Err(ProxyError::InvalidSession);
        }
        let birth = peer::process_start_time(pid).ok_or(ProxyError::InvalidSession)?;
        self.state.session_birth.store(birth, Ordering::Release);
        self.state.session.store(pid, Ordering::Release);
        Ok(())
    }

    #[cfg(windows)]
    pub fn arm_job(
        &self,
        pid: u32,
        job: Arc<crate::local_secret::windows_job::WindowsJob>,
    ) -> Result<(), ProxyError> {
        if self.state.stopped.load(Ordering::Acquire) {
            return Err(ProxyError::Stopped);
        }
        self.state
            .local
            .as_ref()
            .ok_or(ProxyError::InvalidSession)?
            .arm_job(pid, job)
    }

    pub fn stop_if_scope_ended(&mut self, scope: &SecretScope) {
        if &self.state.config.lifetime_scope == scope {
            self.stop();
        }
    }

    /// The job's process-tree owner calls this even if a descendant escaped its
    /// original session; session disappearance is also watched defensively.
    pub fn process_tree_ended(&mut self) {
        self.stop();
    }

    pub fn stop(&mut self) {
        self.state.mark_stopped();
        let _ = self.stop.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.state.forget_keys();
        self.state.ca_key.lock().take();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn forbidden_loopback_ports(&self) -> &[u16] {
        &self.state.config.forbidden_loopback_ports
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn has_signer(&self) -> bool {
        self.state.ca_key.lock().is_some()
    }

    /// Whether the thread that owns the listener still runs. Tests ask this
    /// instead of connecting: once the port is free, another test can take it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn is_listening(&self) -> bool {
        self.thread.is_some()
    }
}

struct BoundProxy {
    listener: std::net::TcpListener,
    ca: rcgen::Certificate,
    ca_key: KeyPair,
    ca_pem: String,
    token: Zeroizing<String>,
    leader: Option<(i32, u64)>,
    #[cfg(unix)]
    continuity: Option<Continuity>,
}

impl BoundProxy {
    fn signer(ca_key: &KeyPair) -> Result<rcgen::Certificate, ProxyError> {
        let mut params = CertificateParams::new(Vec::new())
            .map_err(|_| ProxyError::Initialization("certificate"))?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "AFT per-command secret proxy CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        params
            .self_signed(ca_key)
            .map_err(|_| ProxyError::Initialization("certificate signature"))
    }

    fn fresh() -> Result<Self, ProxyError> {
        let ca_key =
            KeyPair::generate().map_err(|_| ProxyError::Initialization("certificate key"))?;
        let ca = Self::signer(&ca_key)?;
        let ca_pem = ca.pem();
        let mut random = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut random[..])
            .map_err(|_| ProxyError::Initialization("random numbers"))?;
        let token =
            Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&random[..]));
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| ProxyError::Initialization("local port"))?;
        Ok(Self {
            listener,
            ca,
            ca_key,
            ca_pem,
            token,
            leader: None,
            #[cfg(unix)]
            continuity: None,
        })
    }
}

impl Drop for SecretProxy {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(
    listener: std::net::TcpListener,
    state: Arc<State>,
    mut stop: watch::Receiver<bool>,
) {
    use diagnostics::{log_refusal, Reason};
    let Ok(listener) = TcpListener::from_std(listener) else {
        return;
    };
    let mut connections = tokio::task::JoinSet::new();
    let mut monitor = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = monitor.tick() => {
                let session = state.session.load(Ordering::Acquire);
                if let Some(local) = &state.local {
                    if local.armed() && !state.generation_valid() { break; }
                } else if session > 0 && (!state.generation_valid() || !peer::session_alive(session)) { break; }
            }
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Ok(lease) = state.connections.clone().try_acquire_owned() else {
                    log_refusal(&state, Reason::ConnectionLimit, "", "");
                    continue;
                };
                let lease = Arc::new(lease);
                let state = state.clone();
                connections.spawn(async move {
                    #[cfg(all(test, unix))]
                    {
                        let gate = state.test_accept_gate.lock().take();
                        if let Some(gate) = gate {
                            gate.notified().await;
                        }
                    }
                    let session = state.session.load(Ordering::Acquire);
                    let (socket, caller) = if let Some(local) = &state.local {
                        let Some((socket, caller)) = local.accept(socket) else {
                            log_refusal(&state, Reason::ConnectCaller, "", "");
                            return;
                        };
                        (socket, Some(caller))
                    } else {
                        if session <= 0 || !state.generation_valid() || !peer::authorized(&socket, session) || !state.generation_valid() {
                            log_refusal(&state, Reason::ConnectCaller, "", "");
                            return;
                        }
                        (shared_socket::SharedSocket::new(socket), None)
                    };
                    let refused_upload = Arc::new(AtomicBool::new(false));
                    let socket = limits::IdleIo::new(socket, state.idle_timeout())
                        .with_approval_waits(state.approvals.activity())
                        .with_refused_upload_drain(refused_upload.clone());
                    let shared = state.clone();
                    let service = service_fn(move |request| {
                        connect(request, shared.clone(), lease.clone(), refused_upload.clone(), caller.clone())
                    });
                    let result = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(socket), service).with_upgrades().await;
                    // Service errors are refusals already logged by `connect`.
                    if result.is_err_and(|error| !error.is_user()) {
                        log_refusal(&state, Reason::ConnectProtocol, "", "");
                    }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    state.mark_stopped();
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

async fn connect(
    mut request: Request<Incoming>,
    state: Arc<State>,
    lease: Arc<tokio::sync::OwnedSemaphorePermit>,
    refused_upload: Arc<AtomicBool>,
    caller: Option<local::AcceptedPeer>,
) -> Result<Response<Body>, std::io::Error> {
    use diagnostics::Reason;
    let host = request
        .uri()
        .authority()
        .and_then(|value| ConnectAuthority::parse(value.as_str()).ok())
        .map(|authority| authority.host)
        .unwrap_or_default();
    let log = |reason| {
        diagnostics::log_refusal(
            &state,
            reason,
            state
                .config
                .scanned_labels
                .first()
                .map_or("", String::as_str),
            &host,
        );
    };
    let refused = |reason| {
        log(reason);
        if state.local.is_some() {
            if let Some(caller) = &caller {
                caller.close();
            }
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            Ok(refusal(Bytes::from(diagnostics::refusal_line(
                reason, "", "",
            ))))
        }
    };
    if state.stopped.load(Ordering::Acquire) {
        return refused(Reason::Stopped);
    }
    let mut credentials = request.headers().get_all("proxy-authorization").iter();
    let auth_refusal = match credentials.next() {
        None => Some(Reason::ProxyAuthMissing),
        Some(value)
            if value.as_bytes() != state.expected_auth.as_slice()
                || credentials.next().is_some() =>
        {
            Some(Reason::ProxyAuth)
        }
        Some(_) => None,
    };
    // A wrong login on a plain request keeps the refusal of such requests.
    if state.local.is_none()
        && auth_refusal != Some(Reason::ProxyAuthMissing)
        && request.method() != Method::CONNECT
    {
        if let Some(response) = unfilled::refuse_plain_http(&request, &state) {
            return Ok(response);
        }
        return refused(Reason::ConnectMethod);
    }
    if let Some(reason) = auth_refusal {
        // Git sends its login only after the proxy has asked for it.
        if state.local.is_none() && reason != Reason::ProxyAuthMissing {
            return refused(Reason::ProxyAuth);
        }
        diagnostics::log_refusal(&state, reason, "", "");
        // Admission is checked again when a client retries on a new socket.
        // Let Hyper send the challenge before closing this one.
        return Ok(Response::builder()
            .status(StatusCode::PROXY_AUTHENTICATION_REQUIRED)
            .header(hyper::header::PROXY_AUTHENTICATE, "Basic realm=\"aft\"")
            .header(hyper::header::CONNECTION, "close")
            .body(full(Bytes::new()))
            .expect("valid static proxy challenge"));
    }
    if request.method() != Method::CONNECT {
        return refused(Reason::ConnectMethod);
    }
    let Some(authority) = request.uri().authority() else {
        return refused(Reason::ConnectAuthority);
    };
    let Ok(authority) = ConnectAuthority::parse(authority.as_str()) else {
        return refused(Reason::ConnectAuthority);
    };
    if request.headers().get_all("host").iter().any(|h| {
        h.to_str().ok().is_none_or(|h| {
            secret_rules::target::authority_matches_connect(&authority, Some(h), None, "/").is_err()
        })
    }) {
        return refused(Reason::HostMismatch);
    }
    let intercepted = state.opens(&authority).await;
    #[cfg(unix)]
    let intercepted = intercepted
        || state
            .continuity
            .get()
            .is_some_and(|journal| journal.contains(&authority));
    let git_peer: Option<GitPeer> = state.local.as_ref().and_then(|local| {
        let peer = local.git_peer(caller.as_ref()?)?;
        local.recheck(&peer).then_some(peer)
    });
    if state
        .local
        .as_ref()
        .is_some_and(|local| local.guards_other_ports)
        && !state.is_https_port(authority.port)
        && git_peer.is_none()
    {
        // The caller belongs to this command and may be a Git that AFT doesn't
        // trust. It gets an answer, so that Git can say that the proxy refused.
        let reason = Reason::ConnectCaller;
        log(reason);
        return Ok(refusal(Bytes::from(diagnostics::refusal_line(
            reason, "", "",
        ))));
    }
    if state.local.is_some() {
        if !matches!(
            tokio::time::timeout(state.idle_timeout(), state.upstream_route(&authority)).await,
            Ok(Ok(_))
        ) {
            return refused(Reason::ConnectAuthority);
        }
    }
    #[cfg(test)]
    if let Some(peer) = &git_peer {
        state.test_git_peers.lock().push(peer.clone());
    }
    let tls = if intercepted {
        match state.tls_for(&authority.host) {
            Ok(tls) => Some(tls),
            Err(()) => return refused(Reason::TlsConfiguration),
        }
    } else {
        None
    };
    let upstream = if intercepted {
        None
    } else {
        match tokio::time::timeout(state.idle_timeout(), state.upstream_socket(&authority)).await {
            Ok(Ok(socket)) => Some(limits::IdleIo::new(socket, state.idle_timeout())),
            Ok(Err(_)) => return refused(Reason::UpstreamConnect),
            Err(_) => return refused(Reason::UpstreamConnectTimeout),
        }
    };
    tokio::spawn(async move {
        let _lease = lease;
        let Ok(upgraded) = hyper::upgrade::on(&mut request).await else {
            return;
        };
        let mut io = TokioIo::new(upgraded);
        if let Some(upstream) = upstream {
            let mut upstream = unfilled::OnFirstWrite::new(upstream, || {
                state.tunnel_used(&authority.host, authority.port)
            });
            let _ = tokio::io::copy_bidirectional(&mut io, &mut upstream).await;
        } else if let Some(tls) = tls {
            // A client that speaks no TLS here ends its connection. The service
            // hasn't been contacted yet, so none of its bytes go out.
            let Ok(tls) = tokio_rustls::TlsAcceptor::from(Arc::new(tls))
                .accept(io)
                .await
            else {
                return;
            };
            let service = service_fn(move |mut request: Request<Incoming>| {
                let (state, authority, peer) = (state.clone(), authority.clone(), git_peer.clone());
                let caller = caller.clone();
                let refused_upload = refused_upload.clone();
                async move {
                    if let (Some(local), Some(caller)) = (&state.local, &caller) {
                        if !local.recheck_connection(caller) {
                            diagnostics::log_refusal(&state, Reason::ConnectCaller, "", "");
                            local.unverified();
                            caller.close();
                            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                        }
                    }
                    if let (Some(local), Some(peer)) = (&state.local, &peer) {
                        if !local.recheck(peer) {
                            diagnostics::log_refusal(&state, Reason::ConnectCaller, "", "");
                            local.unverified();
                            peer.close();
                            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                        }
                    }
                    if let Some(peer) = peer {
                        request.extensions_mut().insert(peer);
                    }
                    request::forward(request, authority, state, refused_upload)
                        .await
                        .map_err(|never| match never {})
                }
            });
            let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(tls), service)
                .await;
        }
    });
    Ok(Response::new(full(Bytes::new())))
}

fn local_target_allowed(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified()
        }
        std::net::IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(
            || !ip.is_loopback() && !ip.is_unicast_link_local() && !ip.is_unspecified(),
            |ip| local_target_allowed(ip.into()),
        ),
    }
}

/// The token alone is the credential. Node's fetch and Python's urllib send no
/// login at all when the proxy URL has an empty password.
const LOGIN_PASSWORD: &str = "aft";

fn basic_credentials(token: &str) -> Result<Zeroizing<Vec<u8>>, ProxyError> {
    let mut userinfo = Zeroizing::new(Vec::with_capacity(token.len() + 1 + LOGIN_PASSWORD.len()));
    userinfo.extend_from_slice(token.as_bytes());
    userinfo.push(b':');
    userinfo.extend_from_slice(LOGIN_PASSWORD.as_bytes());
    let encoded = base64::encoded_len(userinfo.len(), true)
        .ok_or(ProxyError::Initialization("login length"))?;
    let mut header = Zeroizing::new(vec![0u8; 6 + encoded]);
    header[..6].copy_from_slice(b"Basic ");
    base64::engine::general_purpose::STANDARD
        .encode_slice(&userinfo[..], &mut header[6..])
        .map_err(|_| ProxyError::Initialization("login"))?;
    Ok(header)
}

pub(crate) fn full(bytes: Bytes) -> Body {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

struct SecretBytes(Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for SecretBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub(crate) fn secret_bytes(bytes: Zeroizing<Vec<u8>>) -> Bytes {
    Bytes::from_owner(SecretBytes(bytes))
}

// Brackets belong to an HTTP authority, not an IP SAN, socket lookup or TLS name.
pub(crate) fn network_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn refusal(bytes: Bytes) -> Response<Body> {
    let mut response = Response::new(full(bytes));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Test-build record of `protect_secret_process` calls, so fakes can check that
/// hardening ran before resolution without hardening the shared test process.
#[cfg(any(test, feature = "test-support"))]
pub mod test_hardening {
    use std::cell::Cell;

    /// Set by the audit tests' isolated child processes; only there does
    /// `protect_secret_process` change the real process limits.
    pub const REAL_ENV: &str = "AFT_S4_AUDIT_CHILD";

    thread_local! {
        static HARDENED: Cell<bool> = const { Cell::new(false) };
    }

    pub fn mark() {
        HARDENED.with(|hardened| hardened.set(true));
    }

    /// Whether `protect_secret_process` ran on this thread. Each test runs on
    /// its own thread, so one test's call never satisfies another's check.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn hardened_on_this_thread() -> bool {
        HARDENED.with(Cell::get)
    }
}

#[cfg(test)]
mod local_tests;
#[cfg(all(any(test, feature = "test-support"), unix))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests;
