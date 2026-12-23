use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;
use subc_protocol::scope::ScopeStamp;
use subc_protocol::session::ModuleControlResponseToModule;
use tokio::sync::watch;

use super::model::{Binding, LaunchAuthority, PolicySnapshot};
use super::scope::{validate_scope_identity, Answer, ValidatedEnd};
use super::store::{Store, WriteWait};
use super::{Code, Refusal, ScopeRole};
use crate::db::access_grants::ScopeKey;
use crate::gh_shim::live_owners::{Observed, OwnerList, OwnerView};
use crate::gh_shim_relay::{facade_reply, GhRelay};
use crate::gh_shim_ticket::spawn_metadata::{ColdTaskDecoder, ColdTaskMetadata};

// Launch preparation and write preflight both read bindings through the daemon
// to Plexus. A gh write can wait for that round trip, but a full 4 s read still
// leaves 2 s of the 6 s launch window and 5.75 s of the 9.75 s write preflight
// for other checks.
const BINDING_READ_TIMEOUT: Duration = Duration::from_secs(4);

#[doc(hidden)]
pub type Describe = Arc<
    dyn Fn(
            ScopeStamp,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ModuleControlResponseToModule, String>>
                    + Send,
            >,
        > + Send
        + Sync,
>;
#[doc(hidden)]
pub type EndNotice = Arc<dyn Fn(ScopeStamp) + Send + Sync>;

pub(crate) fn binding_refusal(code: Code, reason: &str, detail: impl Into<String>) -> Refusal {
    let detail = detail.into();
    crate::slog_warn!(
        "gh speech binding verification refused: {}",
        serde_json::json!({"reason": reason, "detail": detail})
    );
    let mut refusal = Refusal::new(code, reason);
    refusal.detail = Some(detail);
    refusal
}

fn binding_unverifiable(detail: impl Into<String>) -> Refusal {
    binding_refusal(Code::AuthorityUnavailable, "binding_unverifiable", detail)
}

static UNCONFIGURED_BINDING_REFUSALS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[doc(hidden)]
pub fn unconfigured_binding_refusals_total() -> u64 {
    UNCONFIGURED_BINDING_REFUSALS.load(std::sync::atomic::Ordering::Relaxed)
}

const UNCONFIGURED_BINDING_LOG_CAP: usize = 4_096;

fn no_binding_row_refusal(agent: &str, detail: String) -> Refusal {
    static LOGGED: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    // Ordinary sessions need not bind any repository to the launching agent.
    // Keep the refusal intact and suppress repeats while the log key is retained.
    log_no_binding_row_refusal(
        &mut LOGGED
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
        agent,
        &detail,
        UNCONFIGURED_BINDING_LOG_CAP,
    );
    let mut refusal = Refusal::new(Code::AuthorityUnavailable, "binding_unverifiable");
    refusal.detail = Some(detail);
    refusal
}

fn log_no_binding_row_refusal(logged: &mut HashSet<String>, agent: &str, detail: &str, cap: usize) {
    let key = agent.to_owned();
    if logged.contains(&key) {
        return;
    }
    // Bound history to 4,096 agents in the long-lived daemon.
    // A new agent clears a full set; an older agent may log once more after that.
    if logged.len() >= cap {
        logged.clear();
    }
    logged.insert(key);
    crate::slog_info!(
        "gh speech binding verification refused: {}",
        serde_json::json!({"reason": "binding_unverifiable", "detail": detail})
    );
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) use test_partners_fixture::TestPartners;
#[cfg(any(test, feature = "test-support"))]
#[path = "test_partners_fixture.rs"]
pub(crate) mod test_partners_fixture;
static RUN: OnceLock<Option<String>> = OnceLock::new();
#[doc(hidden)]
pub fn run_nonce() -> Option<&'static str> {
    RUN.get_or_init(|| {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).ok()?;
        Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    })
    .as_deref()
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct LaunchSeed {
    pub launch: Result<LaunchAuthority, Refusal>,
    pub lifecycle: Option<ScopeStamp>,
    pub coauthor_agent: Option<String>,
    pub session: String,
    pub harness: String,
    pub project_root: String,
}

#[path = "service_automatic.rs"]
mod automatic;
#[doc(hidden)]
pub use automatic::learn_in_background;
#[path = "launch_types.rs"]
pub(crate) mod launch_types;
pub(crate) use launch_types::{LaunchContext, PreparedLaunch};

thread_local! {static LAUNCH:RefCell<Option<LaunchContext>>=const{RefCell::new(None)};}

type CoauthorScope = fn(Option<&str>) -> Box<dyn std::any::Any>;
static COAUTHOR_SCOPE: OnceLock<CoauthorScope> = OnceLock::new();

#[doc(hidden)]
pub fn register_coauthor_scope(enter: CoauthorScope) {
    let _ = COAUTHOR_SCOPE.set(enter);
}

#[doc(hidden)]
pub fn with_launch<T>(seed: Option<LaunchSeed>, storage: &Path, run: impl FnOnce() -> T) -> T {
    let service = seed.as_ref().and_then(|_| lookup(storage));
    with_launch_service(seed, service, run)
}

#[doc(hidden)]
pub fn with_launch_service<T>(
    seed: Option<LaunchSeed>,
    service: Option<Arc<Service>>,
    run: impl FnOnce() -> T,
) -> T {
    let agent = seed
        .as_ref()
        .and_then(|seed| seed.coauthor_agent.as_deref());
    let _coauthor = COAUTHOR_SCOPE.get().map(|enter| enter(agent));
    struct Restore(Option<LaunchContext>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LAUNCH.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let context = seed
        .zip(service)
        .map(|(seed, service)| LaunchContext { seed, service });
    let _restore = Restore(LAUNCH.with(|slot| slot.replace(context)));
    run()
}
pub(crate) fn current() -> Option<LaunchContext> {
    LAUNCH.with(|slot| slot.borrow().clone())
}

struct Runtime {
    handle: tokio::runtime::Handle,
    relay: Weak<GhRelay>,
    describe: Describe,
    generation: String,
    describe_supported: bool,
}

#[derive(Clone)]
struct Cached {
    sent: Instant,
    generation: String,
    reply: Result<ModuleControlResponseToModule, String>,
}

#[doc(hidden)]
pub struct Service {
    pub store: Store,
    cold_task_decoder: OnceLock<ColdTaskDecoder>,
    root: PathBuf,
    runtime: Mutex<Option<Runtime>>,
    lease: Mutex<Option<Arc<crate::cache_location::SpeechServingLease>>>,
    lifecycle: Mutex<lifecycle::State>,
    pending_tasks: Mutex<revocation::PendingTasks>,
    pending_ids: Mutex<HashSet<(String, String)>>,
    #[cfg(any(test, feature = "test-support"))]
    test_partners: Mutex<Option<Arc<TestPartners>>>,
    pending_scopes: Mutex<HashSet<ScopeKey>>,
    committed_scope_ends: watch::Sender<()>,
    pub(crate) admission: Mutex<()>,
    cache: Mutex<HashMap<ScopeKey, Cached>>,
    flights: Mutex<HashMap<ScopeKey, Arc<tokio::sync::Mutex<()>>>>,
    on_end: Mutex<Option<EndNotice>>,
    notified: Mutex<HashSet<ScopeKey>>,
}

mod startup;
#[doc(hidden)]
pub use startup::{OpenedStartup, StartupOwner};

#[derive(Default)]
struct Registry {
    services: HashMap<PathBuf, Arc<Service>>,
    starts: HashMap<PathBuf, std::sync::Weak<StartupOwner>>,
}

static SERVICES: OnceLock<Mutex<Registry>> = OnceLock::new();
// The daemon connection holds this guard in production to retire its own
// service on teardown, so the export must not depend on `test-support`.
pub use lifecycle::RuntimeGuard;
mod lifecycle;
mod revocation;

fn new_service(root: PathBuf) -> Arc<Service> {
    Arc::new(Service {
        store: Store::new(root.join("aft.db")),
        cold_task_decoder: OnceLock::new(),
        root,
        runtime: Mutex::new(None),
        lease: Mutex::new(None),
        lifecycle: Mutex::new(Default::default()),
        pending_tasks: Mutex::new(Default::default()),
        pending_ids: Mutex::new(HashSet::new()),
        #[cfg(any(test, feature = "test-support"))]
        test_partners: Mutex::new(None),
        pending_scopes: Mutex::new(HashSet::new()),
        committed_scope_ends: watch::Sender::new(()),
        admission: Mutex::new(()),
        cache: Mutex::new(HashMap::new()),
        flights: Mutex::new(HashMap::new()),
        on_end: Mutex::new(None),
        notified: Mutex::new(HashSet::new()),
    })
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn service_without_task_decoder_for_test(root: &Path) -> Arc<Service> {
    new_service(key(root))
}
impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpeechService")
            .field("store", &self.store.path())
            .finish_non_exhaustive()
    }
}
fn key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}
pub(crate) fn lookup(root: &Path) -> Option<Arc<Service>> {
    SERVICES
        .get()?
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .services
        .get(&key(root))
        .cloned()
}

#[cfg(test)]
pub(crate) fn start(
    root: &Path,
    relay: &Arc<GhRelay>,
    describe: Describe,
    generation: String,
    describe_supported: bool,
) -> Arc<Service> {
    start_with_task_decoder(root, relay, describe, generation, describe_supported, None)
}

#[doc(hidden)]
pub fn start_with_task_decoder(
    root: &Path,
    relay: &Arc<GhRelay>,
    describe: Describe,
    generation: String,
    describe_supported: bool,
    decoder: Option<ColdTaskDecoder>,
) -> Arc<Service> {
    let root = key(root);
    let mut schema = startup::open_schema(&root);
    register_managed(
        &root,
        &mut schema,
        Runtime::new(relay, describe, generation, describe_supported),
        decoder,
        None,
        None,
    )
    .expect("startup without a connection owner is not fenced")
}

impl Runtime {
    fn new(
        relay: &Arc<GhRelay>,
        describe: Describe,
        generation: String,
        describe_supported: bool,
    ) -> Self {
        Self {
            handle: tokio::runtime::Handle::current(),
            relay: Arc::downgrade(relay),
            describe,
            generation,
            describe_supported,
        }
    }
}

fn register_managed(
    root: &Path,
    schema: &mut Option<crate::db::TrackedConnection>,
    runtime: Runtime,
    decoder: Option<ColdTaskDecoder>,
    notice: Option<EndNotice>,
    owner: Option<&Arc<StartupOwner>>,
) -> Option<Arc<Service>> {
    let mut services = SERVICES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // A live or retired runtime is never reconfigured into its successor.
    // Keeping separate service identities fences late callbacks from the old run.
    let service = services
        .services
        .get(root)
        .filter(|service| {
            !service
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .managed
        })
        .cloned()
        .unwrap_or_else(|| new_service(root.to_path_buf()));
    if let Some(owner) = owner {
        owner.publish(&mut services, root, &service)?;
    } else {
        services
            .services
            .insert(root.to_path_buf(), service.clone());
    }
    if let Some(decoder) = decoder {
        let _ = service.cold_task_decoder.set(decoder);
    }
    if let Some(conn) = schema.take() {
        service.store.keep_schema_connection(conn);
    }
    {
        let mut state = service
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.managed = true;
        state.accepting = true;
    }
    *service
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(runtime);
    service
        .cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    service
        .flights
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    service
        .notified
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    if let Some(notice) = notice {
        service.set_end_notice(notice);
    }
    service.try_serve();
    super::start_view::queue_sweep(root);
    Some(service)
}

impl Service {
    pub(crate) fn decode_cold_task(&self, row: &str) -> Option<ColdTaskMetadata> {
        self.cold_task_decoder.get()?(row)
    }

    pub(crate) fn try_serve(&self) -> bool {
        let lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !lifecycle.accepting {
            return false;
        }
        if self
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none()
        {
            return false;
        }
        let mut held = self.lease.lock().unwrap_or_else(|error| error.into_inner());
        if held.is_none() {
            *held = crate::cache_location::acquire_speech_serving_lease(&self.root).ok();
        }
        held.is_some()
    }

    #[doc(hidden)]
    pub fn set_end_notice(&self, notice: EndNotice) {
        *self
            .on_end
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(notice);
        // Delivery deduplication belongs to the recipient, not the durable
        // authority proof. A replacement worker must be able to replay an end
        // that was persisted before its predecessor lost the connection.
        self.notified
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
    #[doc(hidden)]
    pub fn generation(&self) -> String {
        self.runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|runtime| runtime.generation.clone())
            .unwrap_or_default()
    }

    pub(crate) fn committed_scope_ends(&self) -> watch::Receiver<()> {
        self.committed_scope_ends.subscribe()
    }
    pub(crate) fn check_pending(
        &self,
        incarnation: Option<&str>,
        launch: &LaunchAuthority,
        session: &str,
        task: &str,
    ) -> Result<(), Refusal> {
        self.check_pending_in_memory(incarnation, launch, session, task)?;
        self.store.check_launch(launch)
    }

    /// The part of [`Self::check_pending`] that reads only this process's
    /// pending revocations and scope ends, never the database.
    pub(crate) fn check_pending_in_memory(
        &self,
        incarnation: Option<&str>,
        launch: &LaunchAuthority,
        session: &str,
        task: &str,
    ) -> Result<(), Refusal> {
        if self.identity_pending(session, task) {
            return Err(Refusal::new(
                Code::AuthorityUnavailable,
                "revocation_pending",
            ));
        }
        if incarnation.is_some_and(|inc| {
            self.pending_tasks
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(inc)
        }) {
            return Err(Refusal::new(
                Code::AuthorityUnavailable,
                "revocation_pending",
            ));
        }
        for (role, stamp) in launch.required_scopes() {
            if self
                .pending_scopes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(&ScopeKey::from_stamp(stamp))
            {
                return Err(Refusal::scoped(Code::ScopeEnded, "ended", role));
            }
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn record_end(
        self: &Arc<Self>,
        scope: &ScopeStamp,
        proof: ValidatedEnd,
    ) -> Result<(), Refusal> {
        let work = self.track_finalization();
        let key = ScopeKey::from_stamp(scope);
        if proof.key() != &key || proof.evidence().get("scope") != Some(&serde_json::json!(scope)) {
            return Err(Refusal::scoped(
                Code::ScopeUnknown,
                "unverifiable",
                ScopeRole::Authority,
            ));
        }
        let _gate = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if proof.evidence().get("generation").and_then(Value::as_str)
            != Some(self.generation().as_str())
        {
            return Err(Refusal::scoped(
                Code::ScopeUnknown,
                "unverifiable",
                super::ScopeRole::Authority,
            ));
        }
        self.pending_scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key.clone());
        let result = self.store.record_end(&proof);
        if result.is_ok() {
            self.complete_persisted_end(scope, &key);
        } else {
            let service = Arc::clone(self);
            let scope = scope.clone();
            std::thread::spawn(move || {
                let _work = work;
                let mut delay = Duration::from_millis(100);
                loop {
                    std::thread::sleep(delay);
                    if service.store.record_end(&proof).is_ok() {
                        service.complete_persisted_end(&scope, &key);
                        break;
                    }
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            });
        }
        result
    }

    fn complete_persisted_end(&self, scope: &ScopeStamp, key: &ScopeKey) {
        self.pending_scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(key);
        self.committed_scope_ends.send_replace(());
        if self
            .notified
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key.clone())
        {
            if let Some(notice) = self
                .on_end
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
            {
                notice(scope.clone());
            }
        }
    }
}

impl Service {
    pub(crate) fn record_rpc_end(
        self: &Arc<Self>,
        scope: &ScopeStamp,
        role: ScopeRole,
        selector: &subc_client_rs::ScopeSelector,
        request_generation: &str,
        source: super::scope::ScopedRpcEndSource,
    ) -> Result<(), Refusal> {
        let proof = ValidatedEnd::scoped_rpc(
            scope,
            role,
            selector,
            request_generation,
            &self.generation(),
            source,
        )?;
        self.record_end(scope, proof)
    }

    pub(crate) fn observe_unqualified_end(self: &Arc<Self>, scopes: Vec<(ScopeRole, ScopeStamp)>) {
        let handle = self
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|runtime| runtime.handle.clone());
        let Some(handle) = handle else { return };
        let work = self.track_finalization();
        for (_, scope) in &scopes {
            self.invalidate(scope);
        }
        let service = self.clone();
        // An unqualified provider error is not proof that a particular scope ended.
        // Refresh descriptions asynchronously without delaying the original GitHub reply.
        let _ = handle.spawn(async move {
            let _work = work;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(9_750);
            for (role, scope) in scopes {
                let _ = service.check_scope(&scope, role, deadline).await;
            }
        });
    }
}

#[cfg(test)]
mod tests;

impl LaunchContext {
    pub(crate) fn prepare(&self) -> PreparedLaunch {
        if crate::gh_shim::automatic::launching() {
            return automatic::prepare(self);
        }
        self.prepare_now(crate::gh_shim::manifest_sync::shim_switched_on())
    }

    fn unprepared(&self) -> PreparedLaunch {
        PreparedLaunch {
            context: self.clone(),
            policy: None,
            classification: None,
            bindings: BTreeMap::new(),
            denial: None,
            provisioned: false,
        }
    }

    /// Read what a bot write of this command will need. `learn` also asks who
    /// decides, where nothing else did yet.
    fn prepare_now(&self, learn: bool) -> PreparedLaunch {
        let _work = self.service.track_finalization();
        let started = Instant::now();
        let mut prepared = self.unprepared();
        let mut registration = self.service.register_accepted_policy_with(WriteWait::Mint);
        if learn && matches!(registration, Ok(None)) && self.learn_who_decides(started) {
            registration = self.service.register_accepted_policy_with(WriteWait::Mint);
        }
        let (mut snapshot, desired) = match registration {
            Ok(Some(value)) => value,
            Ok(None) => {
                if let Ok(Some(old)) = self.service.store.latest_policy() {
                    prepared.provisioned = true;
                    prepared.classification = Some(old);
                    prepared.denial = Some(Refusal::new(
                        Code::AuthorityUnavailable,
                        "current_manifest_unverifiable",
                    ));
                }
                return prepared;
            }
            Err(error) => {
                prepared.provisioned = true;
                prepared.classification = self.service.store.latest_policy().ok().flatten();
                prepared.denial = Some(error);
                return prepared;
            }
        };
        prepared.provisioned = true;
        prepared.classification = Some(snapshot.clone());
        let launch = match &self.seed.launch {
            Ok(launch) => launch,
            Err(error) => {
                prepared.denial = Some(error.clone());
                return prepared;
            }
        };
        let handle = {
            let guard = self
                .service
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(runtime) = guard.as_ref() else {
                prepared.denial = Some(binding_unverifiable("no_runtime"));
                return prepared;
            };
            runtime.handle.clone()
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            prepared.denial = Some(binding_unverifiable("inside_tokio_runtime"));
            return prepared;
        }
        let agent = match launch.agent() {
            Ok(agent) => agent,
            Err(error) => {
                prepared.denial = Some(error);
                return prepared;
            }
        };
        let result = handle.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(6).saturating_sub(started.elapsed()),
                async {
                    let deadline = tokio::time::Instant::now()
                        + Duration::from_secs(6).saturating_sub(started.elapsed());
                    let mut retry = crate::gh_shim_relay::PreSendRetry::new(deadline);
                    let reply = retry
                        .run(|| {
                            self.service.read_bindings(
                                &self.seed.project_root,
                                &self.seed.session,
                                agent,
                            )
                        })
                        .await?;
                    if let Some(relay) = self.service.relay() {
                        relay.describe_again(deadline).await;
                    }
                    self.service.refresh_owners(&reply, agent, deadline).await;
                    let reply = facade_reply(&reply);
                    let view = crate::gh_shim::live_owners::for_daemon().view();
                    let mut desired = desired;
                    if view.is_live() != snapshot.is_built_in() {
                        // The answers above changed who decides, and with it
                        // the list this command starts under.
                        (snapshot, desired) = self
                            .service
                            .register_accepted_policy_with(WriteWait::Mint)?
                            .ok_or_else(|| {
                                Refusal::new(
                                    Code::AuthorityUnavailable,
                                    "current_manifest_unverifiable",
                                )
                            })?;
                    }
                    match view {
                        OwnerView::SignedList => {
                            parse_bindings(&desired, &reply, agent, &self.seed.session)
                        }
                        OwnerView::Live(list) => {
                            parse_live_bindings(list.as_deref(), &reply, agent)
                        }
                    }
                },
            )
            .await
            .map_err(|_| binding_unverifiable("start_binding_read_timeout"))?
        });
        match result {
            Ok(bindings) => {
                prepared.policy = Some(snapshot);
                prepared.bindings = bindings;
            }
            Err(error) => prepared.denial = Some(error),
        }
        prepared
    }

    /// Ask Service Connections whether it decides who owns a repository, on a
    /// computer without a signed list. Nothing else connects to it there, so a
    /// computer would never learn that the built-in list is in force. Only asked
    /// where the shim is switched on, and at most once a minute while no answer
    /// comes. Returns whether the built-in list decides now.
    fn learn_who_decides(&self, started: Instant) -> bool {
        if tokio::runtime::Handle::try_current().is_ok() {
            return false;
        }
        let handle = self
            .service
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|runtime| runtime.handle.clone());
        let (Some(handle), Some(relay)) = (handle, self.service.relay()) else {
            return false;
        };
        handle.block_on(async {
            let deadline = tokio::time::Instant::now()
                + Duration::from_secs(6).saturating_sub(started.elapsed());
            relay.describe_first(deadline).await;
        });
        crate::gh_shim::live_owners::for_daemon().view().is_live()
    }
}

impl Service {
    /// The policy in force: the built-in list, or a manifest already accepted by
    /// the shim. The shim owns its JSON records of the latter; the daemon
    /// independently verifies them before writing aft.db.
    pub(crate) fn register_accepted_policy(
        &self,
    ) -> Result<Option<(PolicySnapshot, BTreeMap<String, String>)>, Refusal> {
        self.register_accepted_policy_with(WriteWait::Default)
    }

    fn register_accepted_policy_with(
        &self,
        wait: WriteWait,
    ) -> Result<Option<(PolicySnapshot, BTreeMap<String, String>)>, Refusal> {
        let Some((snapshot, desired, accepted_version)) = crate::gh_shim::capture_speech_policy()?
        else {
            return Ok(None);
        };
        self.store
            .register_policy(&snapshot, accepted_version, wait)?;
        Ok(Some((snapshot, desired)))
    }
}

pub(crate) fn parse_bindings(
    desired: &BTreeMap<String, String>,
    reply: &Value,
    agent: &str,
    _session: &str,
) -> Result<BTreeMap<String, Binding>, Refusal> {
    parse_owned_bindings(desired, true, reply, agent)
}

/// Read a binding reply while Service Connections decides who owns a
/// repository. Its rows need no second opinion from the signed list, but they
/// must all belong to the asking agent. Without a valid list nothing is known
/// about ownership, so no bot write may start.
pub(crate) fn parse_live_bindings(
    list: Option<&OwnerList>,
    reply: &Value,
    agent: &str,
) -> Result<BTreeMap<String, Binding>, Refusal> {
    let list = list.ok_or_else(|| binding_unverifiable("live_owner_list_unread"))?;
    parse_owned_bindings(list.owners(), false, reply, agent)
}

/// Compare the agent a write names with the owner Service Connections lists.
pub(crate) fn require_live_owner(
    list: Option<&OwnerList>,
    repo: &str,
    requested: Option<&str>,
) -> Result<(), Refusal> {
    let owner = list.and_then(|list| list.owner(repo));
    if owner.is_some() && owner == requested {
        return Ok(());
    }
    Err(binding_refusal(
        Code::IdentityConflict,
        "binding_changed",
        format!("live_owner_mismatch: repository={repo:?} live_agent={owner:?} requested_agent={requested:?}"),
    ))
}

fn parse_owned_bindings(
    desired: &BTreeMap<String, String>,
    signed_owners: bool,
    reply: &Value,
    agent: &str,
) -> Result<BTreeMap<String, Binding>, Refusal> {
    let invalid = || binding_unverifiable("invalid_binding");
    let reply = reply
        .get("result")
        .filter(|result| result.get("repo_binding_generation").is_some())
        .unwrap_or(reply);
    let generation = reply
        .get("repo_binding_generation")
        .and_then(Value::as_u64)
        .ok_or_else(|| binding_unverifiable("missing_repo_binding_generation"))?;
    let rows = reply
        .get("bindings")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut found = BTreeMap::new();
    let mut seen = HashSet::new();
    for row in rows {
        let repo = row
            .get("repository")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?
            .to_ascii_lowercase();
        let current = row
            .get("agent_id")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let signed = desired
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(&repo))
            .map(|(_, value)| value.as_str());
        if !seen.insert(repo.clone())
            || (signed_owners && signed != Some(current))
            || current != agent
        {
            let source = if signed_owners { "signed" } else { "live" };
            return Err(binding_refusal(Code::IdentityConflict, "binding_changed", format!(
                "binding_identity_mismatch: repository={repo:?} {source}_agent={signed:?} returned_agent={current:?} launch_agent={agent:?}"
            )));
        }
        if current == agent {
            let handle = row
                .get("app_handle_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(invalid)?;
            found.insert(
                repo,
                Binding {
                    app_handle_id: handle.into(),
                    repo_binding_generation: generation,
                },
            );
        }
    }
    if found.is_empty() {
        let expected: Vec<_> = desired
            .iter()
            .filter(|(_, owner)| owner.as_str() == agent)
            .map(|(repo, _)| repo.as_str())
            .collect();
        let detail = format!("no_binding_row: launch_agent={agent:?} repositories={expected:?}");
        if expected.is_empty() {
            UNCONFIGURED_BINDING_REFUSALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(no_binding_row_refusal(agent, detail));
        }
        return Err(binding_unverifiable(detail));
    }
    Ok(found)
}

impl Service {
    pub(crate) async fn check_scope(
        self: &Arc<Self>,
        scope: &ScopeStamp,
        role: ScopeRole,
        deadline: tokio::time::Instant,
    ) -> Result<(), Refusal> {
        if tokio::time::Instant::now() >= deadline {
            return Err(Refusal::scoped(Code::ScopeUnknown, "timeout", role));
        }
        let key = ScopeKey::from_stamp(scope);
        if self
            .pending_scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&key)
        {
            return Err(Refusal::scoped(Code::ScopeEnded, "ended", role));
        }
        let (generation, describe) = {
            let runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let runtime = runtime
                .as_ref()
                .ok_or_else(|| Refusal::scoped(Code::ScopeUnknown, "unsupported", role))?;
            if !runtime.describe_supported {
                return Err(Refusal::scoped(Code::ScopeUnknown, "unsupported", role));
            }
            (runtime.generation.clone(), Arc::clone(&runtime.describe))
        };
        let flight = self
            .flights
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _flight = tokio::time::timeout_at(deadline, flight.lock())
            .await
            .map_err(|_| Refusal::scoped(Code::ScopeUnknown, "timeout", role))?;
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .filter(|entry| {
                entry.generation == generation && entry.sent.elapsed() < Duration::from_secs(5)
            })
            .cloned();
        let cached = if let Some(cached) = cached {
            cached
        } else {
            let sent = Instant::now();
            let reply = tokio::time::timeout_at(deadline, describe(scope.clone()))
                .await
                .map_err(|_| Refusal::scoped(Code::ScopeUnknown, "timeout", role))?;
            let cached = Cached {
                sent,
                generation: generation.clone(),
                reply,
            };
            // Definitive ends are irreversible evidence, not replaceable cache entries.
            // Validate the received answer before a newer Live/unknown can supersede it.
            if let Ok(reply) = &cached.reply {
                if let Ok(Answer::Ended(proof)) = validate_scope_identity(
                    scope,
                    role,
                    reply,
                    &self.generation(),
                    &cached.generation,
                    crate::db::call_ledger::now_ms() as u64,
                ) {
                    let _ = self.record_end(scope, proof);
                    return Err(Refusal::scoped(Code::ScopeEnded, "ended", role));
                }
            }
            self.remember_probe(scope, &generation, sent, cached.reply.clone());
            self.cache
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&key)
                .cloned()
                .unwrap_or(cached)
        };
        match self.validate_cached_scope(scope, role, &cached)? {
            Answer::Live(_) => Ok(()),
            Answer::Ended(proof) => {
                let _ = self.record_end(scope, proof);
                Err(Refusal::scoped(Code::ScopeEnded, "ended", role))
            }
        }
    }

    fn validate_cached_scope(
        &self,
        scope: &ScopeStamp,
        role: ScopeRole,
        cached: &Cached,
    ) -> Result<Answer, Refusal> {
        let generation = self.generation();
        if generation != cached.generation {
            return Err(Refusal::scoped(Code::ScopeUnknown, "unverifiable", role));
        }
        let reply = cached
            .reply
            .as_ref()
            .map_err(|_| Refusal::scoped(Code::ScopeUnknown, "error", role))?;
        match validate_scope_identity(
            scope,
            role,
            reply,
            &generation,
            &cached.generation,
            crate::db::call_ledger::now_ms() as u64,
        )? {
            Answer::Live(stamp) => {
                if !stamp.owner_authorized {
                    return Err(Refusal::scoped(Code::ScopeUnknown, "unverifiable", role));
                }
                if cached.sent.elapsed() >= Duration::from_secs(5) {
                    return Err(Refusal::scoped(Code::ScopeUnknown, "timeout", role));
                }
                Ok(Answer::Live(stamp))
            }
            answer => Ok(answer),
        }
    }

    /// Recheck cached evidence after queue/binding waits, without a network call
    /// or a nested database transaction inside the final SQLite send gate.
    pub(crate) fn check_cached_scope(
        &self,
        scope: &ScopeStamp,
        role: ScopeRole,
    ) -> Result<(), Refusal> {
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&ScopeKey::from_stamp(scope))
            .cloned()
            .ok_or_else(|| Refusal::scoped(Code::ScopeUnknown, "timeout", role))?;
        match self.validate_cached_scope(scope, role, &cached)? {
            Answer::Live(_) => Ok(()),
            Answer::Ended(_) => Err(Refusal::scoped(Code::ScopeEnded, "ended", role)),
        }
    }
}

/// The registry has already authorized this exact server-generated task lookup.
#[doc(hidden)]
pub fn revoke_task_records(session: &str, task: &str) -> bool {
    crate::gh_shim_ticket::speech_for_task(session, task)
        .into_iter()
        .fold(false, |failed, speech| {
            speech
                .prepared
                .context
                .service
                .revoke_identity(session, task)
                .is_err()
                || failed
        })
}

impl Service {
    pub(crate) fn invalidate(&self, scope: &ScopeStamp) {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&ScopeKey::from_stamp(scope));
    }
    pub(crate) async fn read_bindings(
        &self,
        project: &str,
        session: &str,
        agent: &str,
    ) -> Result<Value, Refusal> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(partners) = self.test_partners() {
            return (partners.bindings)(project, session);
        }
        let relay = {
            let runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            runtime.as_ref().and_then(|runtime| runtime.relay.upgrade())
        }
        .ok_or_else(|| binding_unverifiable("relay_unavailable"))?;
        tokio::time::timeout(
            BINDING_READ_TIMEOUT,
            relay.read_bindings(project, session, agent),
        )
        .await
        .map_err(|_| binding_unverifiable("binding_read_timeout"))?
        .map_err(|error| {
            let mut refusal = binding_unverifiable(format!("binding_read_transport: {error:?}"));
            refusal.retry_before_send = error.unreachable_before_send();
            refusal
        })
    }

    fn relay(&self) -> Option<Arc<crate::gh_shim_relay::GhRelay>> {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        runtime.as_ref().and_then(|runtime| runtime.relay.upgrade())
    }

    /// Read the list of owners again when this binding reply contradicts it.
    /// A failed read leaves the last known owners in place.
    pub(crate) async fn refresh_owners(
        &self,
        reply: &Value,
        agent: &str,
        budget: tokio::time::Instant,
    ) {
        if let (Some(relay), Some(observed)) = (self.relay(), Observed::from_reply(reply, agent)) {
            relay.refresh_owners(&observed, budget).await;
        }
    }

    pub(crate) async fn reserve(
        &self,
        project: &str,
        session: &str,
        scope: &ScopeStamp,
        body: Value,
        deadline: tokio::time::Instant,
    ) -> Result<super::partner::ReservedBotRequest, Refusal> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(partners) = self.test_partners() {
            return (partners.reserve)(project, session, scope, body);
        }
        let relay = {
            let runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            runtime.as_ref().and_then(|runtime| runtime.relay.upgrade())
        }
        .ok_or_else(|| Refusal::new(Code::AuthorityUnavailable, "guard_unsupported"))?;
        relay
            .reserve_bot(project, session, scope, body, deadline)
            .await
    }
}

pub(crate) fn record_service(root: &Path) -> Arc<Service> {
    let root = key(root);
    SERVICES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .services
        .entry(root.clone())
        .or_insert_with(|| new_service(root))
        .clone()
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn record_service_with_task_decoder(root: &Path, decoder: ColdTaskDecoder) -> Arc<Service> {
    let service = record_service(root);
    let _ = service.cold_task_decoder.set(decoder);
    service
}

impl Service {
    pub(crate) fn identity_pending(&self, session: &str, task: &str) -> bool {
        self.pending_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&(session.into(), task.into()))
    }
    pub(crate) fn revoke_identity(
        self: &Arc<Self>,
        session: &str,
        task: &str,
    ) -> Result<(), Refusal> {
        let work = self.track_finalization();
        let _gate = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let identity = (session.to_string(), task.to_string());
        let first = self
            .pending_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(identity.clone());
        let attempt = || {
            for inc in self.store.incarnation_for_task(session, task)? {
                self.store.revoke(&inc, "cancelled")?;
            }
            Ok::<_, Refusal>(())
        };
        let result = attempt();
        if result.is_ok() {
            self.pending_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&identity);
        } else if first {
            let service = Arc::clone(self);
            std::thread::spawn(move || {
                let _work = work;
                let mut delay = Duration::from_millis(100);
                loop {
                    std::thread::sleep(delay);
                    let result = service
                        .store
                        .incarnation_for_task(&identity.0, &identity.1)
                        .and_then(|incs| {
                            for inc in incs {
                                service.store.revoke(&inc, "cancelled")?;
                            }
                            Ok(())
                        });
                    if result.is_ok() {
                        service
                            .pending_ids
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .remove(&identity);
                        break;
                    }
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            });
        }
        result
    }
}

#[doc(hidden)]
pub fn revoke_at(path: &Path, session: &str, task: &str) -> bool {
    let Some(root) = path.parent() else {
        return true;
    };
    record_service(root).revoke_identity(session, task).is_err()
}

#[doc(hidden)]
pub fn revocation_pending(session: &str, task: &str) -> bool {
    SERVICES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .services
        .values()
        .any(|service| service.identity_pending(session, task))
}

impl Service {
    #[doc(hidden)]
    pub fn remember_probe(
        &self,
        scope: &ScopeStamp,
        generation: &str,
        sent: Instant,
        reply: Result<ModuleControlResponseToModule, String>,
    ) {
        if self.generation() != generation {
            return;
        }
        let key = ScopeKey::from_stamp(scope);
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if cache.get(&key).is_some_and(|entry| entry.sent > sent) {
            return;
        }
        cache.insert(
            key,
            Cached {
                sent,
                generation: generation.into(),
                reply,
            },
        );
    }
}

impl Service {
    pub(crate) fn require_posting_guards(&self, codemode: bool) -> Result<(), Refusal> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(partners) = self.test_partners() {
            return if partners.expect_placed.is_some()
                && (!codemode || partners.run_placed.is_some())
                && partners.reserved_send_placed
            {
                Ok(())
            } else {
                Err(Refusal::new(
                    Code::AuthorityUnavailable,
                    "guard_unsupported",
                ))
            };
        }
        super::partner::require_plex_guards(codemode)?;
        super::partner::require_reserved_send()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_seal_failure(&self) -> Option<Refusal> {
        self.test_partners()
            .and_then(|partners| partners.seal_failure.clone())
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        debug_assertions,
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    pub(crate) fn install_test_partners(&self, partners: Arc<TestPartners>) {
        *self
            .test_partners
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(partners);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_partners(&self) -> Option<Arc<TestPartners>> {
        self.test_partners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        debug_assertions,
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    pub(crate) fn expire_test_scope_cache(&self) {
        for cached in self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values_mut()
        {
            cached.sent -= Duration::from_secs(6);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_before_final_gate(&self) {
        if let Some(partners) = self.test_partners() {
            if let Some(hook) = &partners.before_final_gate {
                hook();
            }
        }
    }
}
