use std::collections::VecDeque;

use super::*;
use crate::config::{Config, RerankBackendKind, RerankConfig, SemanticBackend};

const FAKE_SECRET: &str = "test-vault-secret-not-for-debug";

#[derive(Default)]
struct Stub {
    replies: Mutex<VecDeque<VaultResult<u64>>>,
    reads: Mutex<Vec<String>>,
}

impl VaultSource for Stub {
    fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential> {
        Box::pin(async move {
            self.reads.lock().push(id.into());
            self.replies
                .lock()
                .pop_front()
                .unwrap_or(Ok(1))
                .and_then(|version| VaultCredential::from_payload(FAKE_SECRET.as_bytes(), version))
        })
    }

    fn report_auth_failure<'a>(&'a self, _: &'a str, _: u64) -> VaultFuture<'a, ()> {
        Box::pin(async { panic!("a scheduled read cannot report a provider 401") })
    }
}

fn config_for(id: &str) -> Config {
    let mut config = Config::default();
    config.semantic.backend = SemanticBackend::OpenAiCompatible;
    config.semantic.api_key =
        Some(serde_json::from_value(serde_json::json!(format!("{{vault:{id}}}"))).unwrap());
    config
}

fn held(config: &Config) -> Weak<HeldKey> {
    config
        .semantic
        .api_key
        .as_ref()
        .unwrap()
        .vault()
        .unwrap()
        .held()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn reads_ahead_shares_across_roots_and_retires_the_old_key_on_config_change() {
    const OLD: &str = "apikey:old";
    const NEW: &str = "apikey:new";
    let stub = Arc::new(Stub::default());
    let vault = ProviderVault::new(stub.clone(), Handle::current());
    let mut one = config_for(OLD);
    let mut two = config_for(OLD);
    two.search.rerank = Some(RerankConfig {
        backend: Some(RerankBackendKind::Remote),
        api_key: two.semantic.api_key.clone(),
        ..Default::default()
    });
    let detached = two.clone();
    one.attach_provider_vault(Some(&vault));
    two.attach_provider_vault(Some(&vault));
    let old = held(&one);
    assert!(old.ptr_eq(&held(&two)));
    assert!(old.ptr_eq(
        &two.search
            .rerank
            .as_ref()
            .unwrap()
            .api_key
            .as_ref()
            .unwrap()
            .vault()
            .unwrap()
            .held()
            .unwrap()
    ));
    assert_eq!(two.semantic, detached.semantic);
    assert_eq!(two.search, detached.search);
    assert_eq!(
        serde_json::to_value(&two).unwrap(),
        serde_json::to_value(&detached).unwrap()
    );

    let old_worker_copy = two.clone();
    tokio::task::yield_now().await;
    assert_eq!(&*stub.reads.lock(), &[OLD]);
    tokio::time::advance(REFRESH).await;
    tokio::task::yield_now().await;
    assert_eq!(&*stub.reads.lock(), &[OLD, OLD]);
    let material = Arc::downgrade(&old.upgrade().unwrap().current().unwrap());

    let mut replacement = config_for(NEW);
    replacement.attach_provider_vault(Some(&vault));
    one = replacement;
    drop(two);
    assert!(old.upgrade().is_none());
    assert!(material.upgrade().is_none());
    // Copies used by old workers do not prolong the retired key's life.
    assert!(held(&old_worker_copy).upgrade().is_none());
    tokio::task::yield_now().await;
    assert_eq!(&*stub.reads.lock(), &[OLD, OLD, NEW]);
    tokio::time::advance(REFRESH).await;
    tokio::task::yield_now().await;
    assert_eq!(&*stub.reads.lock(), &[OLD, OLD, NEW, NEW]);
    assert!(held(&one).upgrade().unwrap().current().is_some());
}

#[tokio::test(start_paused = true)]
async fn transient_backoff_keeps_last_key_and_refusal_revokes_it_until_refreshed() {
    let stub = Arc::new(Stub::default());
    stub.replies.lock().extend(
        [Ok(7)]
            .into_iter()
            .chain([Err(ReadError::Unavailable); 8])
            .chain([
                Err(ReadError::NotGranted),
                Err(ReadError::NotGranted),
                Ok(8),
            ]),
    );
    let vault = ProviderVault::new(stub.clone(), Handle::current());
    let key = vault.hold("apikey:provider");
    assert!(key.current().is_none());
    tokio::task::yield_now().await;
    assert_eq!(key.current().unwrap().version(), 7);
    tokio::time::advance(REFRESH).await;
    tokio::task::yield_now().await;
    assert_eq!(stub.reads.lock().len(), 2);
    for (count, wait) in [1, 2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
        assert_eq!(key.current().unwrap().version(), 7);
        tokio::time::advance(Duration::from_millis(wait * 1000 - 1)).await;
        tokio::task::yield_now().await;
        assert_eq!(stub.reads.lock().len(), count + 2);
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(stub.reads.lock().len(), count + 3);
    }
    assert!(key.current().is_none());
    for count in [11, 12] {
        tokio::time::advance(REFRESH).await;
        tokio::task::yield_now().await;
        assert_eq!(stub.reads.lock().len(), count);
    }
    assert_eq!(key.current().unwrap().version(), 8);
}

#[test]
fn refusal_diagnostic_only_repeats_when_the_problem_changes() {
    let mut state = KeyState::default();
    for (read, diagnostic) in [
        (ReadError::NotFound, Some(ReadError::NotFound)),
        (ReadError::NotFound, None),
        (ReadError::NotGranted, Some(ReadError::NotGranted)),
        (ReadError::NotGranted, None),
        (ReadError::Revoked, Some(ReadError::Revoked)),
    ] {
        assert_eq!(state.keep(Err(read)), diagnostic);
    }
    state.keep(VaultCredential::from_payload(FAKE_SECRET.as_bytes(), 8));
    assert_eq!(
        state.keep(Err(ReadError::Revoked)),
        Some(ReadError::Revoked)
    );
}

#[tokio::test(start_paused = true)]
async fn cache_miss_never_waits_for_vault_or_sends_without_a_key() {
    let stub = Arc::new(Stub::default());
    let vault = ProviderVault::new(stub.clone(), Handle::current());
    let key = vault.hold("apikey:example");
    let result = send_with_vault_retry(
        &key,
        Instant::now() + Duration::from_secs(60),
        || "no key",
        |_, _| -> Result<u16, _> { panic!("a request without its configured key must not send") },
        |status| *status == 401,
    );
    assert_eq!(result, Err("no key"));
    assert!(stub.reads.lock().is_empty());
    tokio::task::yield_now().await;
    assert_eq!(stub.reads.lock().len(), 1);
}

#[test]
fn refresh_does_not_restore_a_rejected_record_version() {
    let mut state = KeyState::default();
    state.rejected.insert(5);
    state.keep(VaultCredential::from_payload(FAKE_SECRET.as_bytes(), 5));
    assert!(state.current.is_none());
    state.keep(VaultCredential::from_payload(FAKE_SECRET.as_bytes(), 6));
    assert_eq!(state.current.unwrap().version(), 6);
}

#[tokio::test]
async fn debug_and_serialization_never_print_credential_material() {
    let vault = ProviderVault::new(Arc::new(Stub::default()), Handle::current());
    let mut config = config_for("apikey:example");
    config.attach_provider_vault(Some(&vault));
    let held = held(&config).upgrade().unwrap();
    tokio::task::yield_now().await;
    let key = held.current().unwrap();
    let header = key.authorization();
    let mut request =
        reqwest::Request::new(reqwest::Method::GET, "http://localhost".parse().unwrap());
    request
        .headers_mut()
        .insert(reqwest::header::AUTHORIZATION, header.clone());
    for rendered in [
        format!("{vault:?}"),
        format!("{held:?}"),
        format!("{key:?}"),
        format!("{:?}", held.state.lock()),
        format!("{header:?}"),
        format!("{request:?}"),
        format!("{config:?}"),
        serde_json::to_string(&config).unwrap(),
    ] {
        assert!(!rendered.contains(FAKE_SECRET), "{rendered}");
    }
    assert!(header.is_sensitive());
}

/// Right after a start, the vault can refuse a key that AFT may read a moment
/// later. The key has to arrive then, and not with the next five-minute read.
#[tokio::test(start_paused = true)]
async fn a_refusal_right_after_the_start_is_asked_again_soon() {
    for refusal in [
        ReadError::NotFound,
        ReadError::NotGranted,
        ReadError::Refused,
    ] {
        let stub = Arc::new(Stub::default());
        stub.replies
            .lock()
            .extend([Err(refusal), Err(refusal), Ok(3)]);
        let vault = ProviderVault::new(stub.clone(), Handle::current());
        let key = vault.hold("apikey:provider");
        tokio::task::yield_now().await;
        assert_eq!(key.cached_failure(), Some(ReadError::Unavailable));
        for seconds in [1, 2] {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(key.current().unwrap().version(), 3, "{refusal:?}");
    }

    // A key that stays refused is reported as refused, and read less often.
    let stub = Arc::new(Stub::default());
    stub.replies.lock().extend([Err(ReadError::NotFound); 12]);
    let vault = ProviderVault::new(stub.clone(), Handle::current());
    let key = vault.hold("apikey:absent");
    tokio::task::yield_now().await;
    for _ in 0..60 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(key.cached_failure(), Some(ReadError::NotFound));
    assert_eq!(stub.reads.lock().len(), 6);
}
