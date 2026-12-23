//! Read-ahead for user-configured provider credentials. Requests only ask the
//! vault themselves after a provider rejects a cached key with HTTP 401.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use reqwest::header::HeaderValue;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use zeroize::Zeroizing;

const REFRESH: Duration = Duration::from_secs(5 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// The vault refuses AFT's first reads after a start: the daemon hasn't
/// recognised the module yet, so its declared grants don't count. A refusal
/// this early is retried like an outage and not believed.
const RECOGNITION: Duration = Duration::from_secs(30);

type VaultResult<T> = Result<T, ReadError>;
pub type VaultFuture<'a, T> = Pin<Box<dyn Future<Output = VaultResult<T>> + Send + 'a>>;

/// A bounded vocabulary of vault failures. Never retain peer-supplied messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    Unavailable,
    NotFound,
    NotGranted,
    AuthRequired,
    Revoked,
    Refused,
    InvalidKey,
}

pub trait VaultSource: Send + Sync {
    fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential>;
    fn report_auth_failure<'a>(&'a self, id: &'a str, version: u64) -> VaultFuture<'a, ()>;
}

pub struct VaultCredential {
    token: Zeroizing<Vec<u8>>,
    version: u64,
}

impl VaultCredential {
    pub fn from_payload(payload: &[u8], version: u64) -> Result<Self, ReadError> {
        let token = std::str::from_utf8(payload)
            .map_err(|_| ReadError::InvalidKey)?
            .trim();
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(ReadError::InvalidKey);
        }
        Ok(Self {
            token: Zeroizing::new(token.as_bytes().to_vec()),
            version,
        })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn authorization(&self) -> HeaderValue {
        sensitive_bearer(&self.token).expect("validated vault API key")
    }
}

impl std::fmt::Debug for VaultCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultCredential")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Keep the HTTP header's backing allocation zeroizing even if it is cloned.
pub fn sensitive_bearer(token: &[u8]) -> Result<HeaderValue, reqwest::header::InvalidHeaderValue> {
    let mut bearer = Zeroizing::new(Vec::with_capacity(7 + token.len()));
    bearer.extend_from_slice(b"Bearer ");
    bearer.extend_from_slice(token);
    let mut header = HeaderValue::from_maybe_shared(bytes::Bytes::from_owner(bearer))?;
    header.set_sensitive(true);
    Ok(header)
}

/// Send from the cache, then make at most one more attempt if the provider
/// answers 401. The boolean tells callers not to retry an exchange that has
/// already used its authentication retry.
pub fn send_with_vault_retry<T, E>(
    key: &Arc<HeldKey>,
    deadline: Instant,
    unavailable: impl Fn() -> E,
    mut send: impl FnMut(HeaderValue, Duration) -> Result<T, E>,
    unauthorized: impl Fn(&T) -> bool,
) -> Result<(T, bool), E> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or_else(&unavailable)
    };
    let first = key.current().ok_or_else(&unavailable)?;
    let response = send(first.authorization(), remaining()?)?;
    if !unauthorized(&response) {
        return Ok((response, false));
    }
    let used = first.version();
    drop((response, first));
    let fresh = key
        .reread_after_401(used, deadline)
        .ok_or_else(&unavailable)?;
    let response = send(fresh.authorization(), remaining()?)?;
    if unauthorized(&response) {
        key.report_401(fresh.version());
    }
    Ok((response, true))
}

/// Shared by the process. The registry does not keep a key alive.
pub struct ProviderVault {
    source: Arc<dyn VaultSource>,
    runtime: Handle,
    keys: Mutex<HashMap<String, Weak<HeldKey>>>,
}

impl ProviderVault {
    pub fn new(source: Arc<dyn VaultSource>, runtime: Handle) -> Self {
        Self {
            source,
            runtime,
            keys: Mutex::default(),
        }
    }

    pub(crate) fn hold(&self, id: &str) -> Arc<HeldKey> {
        let mut keys = self.keys.lock();
        if let Some(key) = keys.get(id).and_then(Weak::upgrade) {
            return key;
        }
        keys.retain(|_, key| key.strong_count() > 0);
        let key = Arc::new(HeldKey {
            id: id.into(),
            source: Arc::clone(&self.source),
            runtime: self.runtime.clone(),
            state: Mutex::default(),
            reading: Arc::default(),
            retry_soon: Arc::default(),
            refresh: std::sync::OnceLock::new(),
        });
        let task = self.runtime.spawn(refresh_key(
            Arc::downgrade(&key),
            Arc::clone(&key.source),
            key.id.clone(),
            Arc::clone(&key.reading),
            Arc::clone(&key.retry_soon),
        ));
        let _ = key.refresh.set(task.abort_handle());
        keys.insert(id.to_owned(), Arc::downgrade(&key));
        key
    }
}

impl std::fmt::Debug for ProviderVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderVault").finish_non_exhaustive()
    }
}

pub struct HeldKey {
    id: String,
    source: Arc<dyn VaultSource>,
    runtime: Handle,
    state: Mutex<KeyState>,
    reading: Arc<tokio::sync::Mutex<()>>,
    retry_soon: Arc<tokio::sync::Notify>,
    refresh: std::sync::OnceLock<AbortHandle>,
}

#[derive(Debug, Default)]
struct KeyState {
    current: Option<Arc<VaultCredential>>,
    problem: Option<ReadError>,
    rejected: BTreeSet<u64>,
}

impl KeyState {
    // Returns whether the new failure must be logged.
    fn keep(&mut self, result: VaultResult<VaultCredential>) -> Option<ReadError> {
        match result {
            Ok(key) => {
                self.current = (!self.rejected.contains(&key.version)).then(|| Arc::new(key));
                self.problem = None;
                None
            }
            Err(error) => {
                if error != ReadError::Unavailable {
                    self.current = None;
                }
                (self.problem.replace(error) != Some(error)).then_some(error)
            }
        }
    }
}

impl HeldKey {
    pub fn current(&self) -> Option<Arc<VaultCredential>> {
        self.state.lock().current.clone()
    }

    /// Why the cache cannot supply a key. An unfinished read is unavailable,
    /// but an outage need not prevent use of a key that is already cached.
    pub fn cached_failure(&self) -> Option<ReadError> {
        let state = self.state.lock();
        state
            .current
            .is_none()
            .then(|| state.problem.unwrap_or(ReadError::Unavailable))
    }

    fn keep(&self, result: VaultResult<VaultCredential>) -> Option<ReadError> {
        let mut state = self.state.lock();
        let changed_problem = state.keep(result);
        if let Some(error) = changed_problem {
            if error == ReadError::Unavailable {
                crate::slog_warn!("cannot read API key {} from the CortexKit vault; retrying (cached key available: {})", self.id, state.current.is_some());
            } else {
                crate::slog_warn!("CortexKit vault refused API key {} ({:?}); check the credential and AFT's read grant", self.id, error);
            }
        }
        changed_problem
    }

    /// Only the request that received a 401 waits, and only within its existing deadline.
    pub fn reread_after_401(
        self: &Arc<Self>,
        used: u64,
        deadline: Instant,
    ) -> Option<Arc<VaultCredential>> {
        let time_left = deadline.checked_duration_since(Instant::now())?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let key = Arc::clone(self);
        let task = self.runtime.spawn(async move {
            let result = tokio::time::timeout_at(deadline.into(), async {
                let _reading = key.reading.lock().await;
                if key.current().is_some_and(|current| current.version == used) {
                    if key.keep(key.source.read_key(&key.id).await) == Some(ReadError::Unavailable)
                    {
                        key.retry_soon.notify_one();
                    }
                }
                key.current()
            })
            .await
            .ok()
            .flatten();
            let _ = tx.send(result);
        });
        match rx.recv_timeout(time_left) {
            Ok(result) => result,
            Err(_) => {
                task.abort();
                None
            }
        }
    }

    pub fn report_401(&self, version: u64) {
        {
            let mut state = self.state.lock();
            if !state.rejected.insert(version) {
                return;
            }
            if state
                .current
                .as_ref()
                .is_some_and(|key| key.version == version)
            {
                state.current = None;
            }
        }
        // The rejected version is already unsendable; reporting need not take
        // any more of the caller's deadline.
        let source = Arc::clone(&self.source);
        let id = self.id.clone();
        self.runtime.spawn(async move {
            if let Err(error) = source.report_auth_failure(&id, version).await {
                crate::slog_warn!("CortexKit vault did not take AFT's HTTP 401 report for API key {} version {} ({:?})", id, version, error);
            }
        });
    }
}

impl std::fmt::Debug for HeldKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldKey")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for HeldKey {
    fn drop(&mut self) {
        if let Some(task) = self.refresh.get() {
            task.abort();
        }
    }
}

async fn refresh_key(
    key: Weak<HeldKey>,
    source: Arc<dyn VaultSource>,
    id: String,
    reading: Arc<tokio::sync::Mutex<()>>,
    retry_soon: Arc<tokio::sync::Notify>,
) {
    let mut retry = FIRST_RETRY;
    let started = tokio::time::Instant::now();
    loop {
        let delay = {
            let _reading = reading.lock().await;
            let mut result = source.read_key(&id).await;
            if started.elapsed() < RECOGNITION
                && matches!(
                    result,
                    Err(ReadError::NotFound | ReadError::NotGranted | ReadError::Refused)
                )
            {
                result = Err(ReadError::Unavailable);
            }
            let unavailable = matches!(result, Err(ReadError::Unavailable));
            let Some(key) = key.upgrade() else { return };
            key.keep(result);
            if unavailable {
                let delay = retry;
                retry = (retry * 2).min(MAX_RETRY);
                delay
            } else {
                retry = FIRST_RETRY;
                REFRESH
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = retry_soon.notified() => {
                // A 401-triggered read can find an outage while the regular
                // reader is still waiting for its five-minute refresh.
                tokio::time::sleep(FIRST_RETRY).await;
                retry = FIRST_RETRY * 2;
            }
        }
    }
}

#[cfg(test)]
#[path = "provider_vault_tests.rs"]
mod config_tests;
