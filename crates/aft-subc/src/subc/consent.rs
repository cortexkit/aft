//! Cingulate consent client for authenticated Alfonso tool calls.
//!
//! When the access policy says `ask` for a worker's in-process tool call, the
//! call is held while the question goes to Cingulate (`consent.request`,
//! `consent.await`, `consent.withdraw`). Cingulate routes a worker's ask to its
//! head and, if escalated, to the user in the Alfonso apps. AFT never shows a
//! host prompt for these calls and never falls back to one. If Cingulate
//! restarts during a wait, the call can resume waiting on the same card.
//! An agent's scripted tool calls (codemode) use the same machinery under
//! their run scope, without `head_policy`. A worker's scripted calls still
//! refuse permission asks with `permission_ask_unavailable`.
//!
//! A direct call is held for at most the route's reply budget
//! (never more than 100 s); an ask still open then ends the call with
//! `access_pending`, and the persisted ask (see [`crate::db::access_asks`]) lets
//! the retried call pick up the same Cingulate ask by its original call key
//! until the file-access card has been idle for a day.
//! Once an answer arrives, local application gets a separate bounded wait;
//! exhausting that wait asks for an immediate retry, not another notification
//! from Cingulate.
//! Program calls instead publish a held-reply/v1 consent result and retain the
//! real terminal result in the call ledger. Their permission waits share one
//! ten-minute allowance per run; expiry withdraws the ask and refuses the call.
//! Receiving an answer stops that call's allowance accounting before execution.
//! Readers declaring held-update/v1 also receive a durable non-terminal
//! running update at approval, before the call's terminal late result.
//!
//! Wire contract (Cingulate's requester contract, `tool_permission` asks): a
//! management-surface route to the `cingulate` module, opened by AFT's own
//! principal (`reserved:aft`) under the asking route's scope stamp. Cingulate
//! takes the asker and its head only from that stamp. Each request is
//! `{"method", "params"}` and each reply `{"result"}`; refusals arrive as
//! module error frames carrying a code and message.
//! - `consent.request {kind, call_key, tool, operation, paths, reason,
//!   args_hash, pattern, head_policy?, require_presence?, everyday?}` returns `{elicitation_id}`; repeating a
//!   call key returns the same id. `head_policy` is sent on worker-scope asks
//!   only. `everyday: true` is sent only while the daemon's catalog lists
//!   `card-check-setting/v1` for Cingulate. Only a saved card of an earlier
//!   version still has `require_presence: true`, which is sent only while the
//!   catalog lists `card-presence/v1` (see [`presence`]).
//!   A local head's file card can include `scopes` and `suggested_is` while
//!   Approvals lists `folder-choice/v1`. Its `allow_scope` reply then names
//!   the chosen scope in `granted_pattern`.
//! - `consent.await {elicitation_id, timeout_ms}` returns the ask's record once
//!   it leaves its pending states or the timeout (at most 120 s) passes.
//! - `consent.withdraw {elicitation_id}` settles a pending ask as
//!   `access_withdrawn` and returns the record. An ask that was answered before
//!   comes back unchanged, and [`answers`] keeps that answer.
use super::*;
use crate::access_policy::{
    AccessGrant, AccessOperation, AccessPolicy, AskRoute, GrantKind, HeadPolicy,
};
use crate::db::access_asks::{self as asks, AskKey, Permission};
use aft_base::windows_path::consent_path_text;
use std::future::Future;
use std::pin::Pin;
use subc_protocol::scope::{ScopeKind, ScopeSelector};

#[cfg(any(test, feature = "test-hooks"))]
#[path = "consent_test_hooks.rs"]
pub(in crate::subc) mod test_hooks;

#[path = "consent_answers.rs"]
pub(super) mod answers;
#[path = "consent_expiry.rs"]
pub(super) mod expiry;
mod folder_choice;
#[cfg(unix)]
pub(super) mod password;
pub(crate) mod person_stop;
#[path = "card_presence.rs"]
pub(super) mod presence;
#[path = "sandbox_escape.rs"]
pub(super) mod sandbox_escape;

pub(super) const CINGULATE_MODULE_ID: &str = "cingulate";

/// Cingulate refuses an envelope larger than this many bytes.
const MAX_ENVELOPE_BYTES: usize = 1_310_720;
/// Cingulate holds one `consent.await` for at most this long.
const MAX_AWAIT: Duration = Duration::from_millis(120_000);

/// Clients give a call without a declared reply budget at least this long
/// (the shortest supported transport deadline).
const UNDECLARED_REPLY_BUDGET: Duration = Duration::from_secs(25);
/// Time kept back from the reply budget to run the approved call and deliver it.
pub const RERUN_MARGIN: Duration = Duration::from_secs(5);
/// Direct calls are never held longer than this, whatever their reply budget.
const MAX_HOLD: Duration = Duration::from_secs(100);
/// Mirrors the Basal codemode runner's ten-minute person-wait allowance;
/// keep this provider-side backstop in step with the runner's allowance.
/// Basal's authoritative accounting survives restarts. This allowance resets
/// with a fresh RunScope; pending calls fail closed as not_started on restart.
const RUN_PERMISSION_ALLOWANCE: Duration = Duration::from_secs(10 * 60);
pub const ACCESS_TIMEOUT: &str = "access_timeout";

pub(super) fn program_reply_deadline() -> Instant {
    Instant::now() + RUN_PERMISSION_ALLOWANCE + UNDECLARED_REPLY_BUDGET
}

pub(super) fn held_frame(
    ver: u8,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
) -> Result<WriterFrame, SubcError> {
    use cortexkit_role_tool_provider::result::held_reasons;
    // The permission hold has no tool output yet. Empty text keeps a valid
    // content part without giving the runner instructions to retry the call.
    let frame = wire::build_held_frame(ver, route, corr, flags, held_reasons::CONSENT, None)?;
    Ok(WriterFrame::held(frame, held_reasons::CONSENT, false))
}

async fn approved_command_started(call: &HeldCall, approval_key: &str) -> Result<(), String> {
    // Older consumers may mistake any late entry for the answer. Only the
    // capabilities negotiated on the call identity can enable a non-terminal
    // reason update.
    if !call.identity.held_update || !call.identity.held_reply || !call.identity.tool_result_body {
        return Ok(());
    }
    let Some(key) = call
        .ledger_key
        .clone()
        .filter(|_| call.identity.run_owner.is_some())
    else {
        return Ok(());
    };
    let approval_key = approval_key.to_owned();
    with_db(call, move |conn, _| {
        crate::db::call_ledger::record_running_update(
            conn,
            &key,
            &approval_key,
            crate::db::call_ledger::now_ms(),
        )
        .map(|_| ())
    })
    .await
}

#[derive(Default)]
pub struct RunPermissionBudget(StdMutex<RunPermissionClock>);

#[derive(Default)]
struct RunPermissionClock {
    spent: Duration,
    waiting: u32,
    updated: Option<Instant>,
    calls: std::collections::HashSet<(RouteChannel, u64)>,
    #[cfg(any(test, feature = "test-hooks"))]
    now: Option<Instant>,
}

impl RunPermissionClock {
    fn update(&mut self) {
        let now = Instant::now();
        #[cfg(any(test, feature = "test-hooks"))]
        let now = self.now.unwrap_or(now);
        if let Some(previous) = self.updated {
            self.spent = self.spent.saturating_add(
                now.saturating_duration_since(previous)
                    .saturating_mul(self.waiting),
            );
        }
        self.updated = Some(now);
    }
}

impl RunPermissionBudget {
    pub fn remaining(&self) -> Duration {
        let mut clock = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clock.update();
        RUN_PERMISSION_ALLOWANCE.saturating_sub(clock.spent)
    }

    fn wait(self: &Arc<Self>, route: RouteChannel, corr: u64) -> RunPermissionWait {
        let mut clock = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clock.update();
        if clock.calls.insert((route, corr)) {
            clock.waiting += 1;
        }
        RunPermissionWait {
            budget: self.clone(),
            route,
            corr,
        }
    }

    fn stop(&self, route: RouteChannel, corr: u64) {
        let mut clock = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clock.update();
        if clock.calls.remove(&(route, corr)) {
            clock.waiting -= 1;
        }
    }

    #[cfg(all(feature = "test-hooks", unix))]
    pub fn advance(&self, elapsed: Duration) {
        let mut clock = self.0.lock().unwrap();
        let now = clock.now.unwrap_or_else(Instant::now);
        clock.now = Some(now + elapsed);
        clock.update();
    }
}

struct RunPermissionWait {
    budget: Arc<RunPermissionBudget>,
    route: RouteChannel,
    corr: u64,
}

impl Drop for RunPermissionWait {
    fn drop(&mut self) {
        self.budget.stop(self.route, self.corr);
    }
}

fn run_permission_budget(call: &HeldCall) -> Option<&Arc<RunPermissionBudget>> {
    call.identity.run_owner.as_ref()?;
    Some(&call.identity.run_scope.get()?.permission_budget)
}
/// How often a held call checks for cancellation, route close and scope end.
const SIGNAL_POLL: Duration = Duration::from_millis(100);
/// Bound on one `consent.request` or `consent.withdraw` round trip.
pub const UNARY_TIMEOUT: Duration = Duration::from_secs(10);
/// A received answer must not depend on a second notification from Cingulate.
const SETTLED_WAIT: Duration = Duration::from_secs(5);
pub const ACCESS_RETRY_MESSAGE: &str = "The permission answer has been received but is still being applied. Retry this same call now; do not wait for another resume.";

fn settled_wait_budget() -> Duration {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let ms = test_hooks::SETTLED_WAIT_OVERRIDE_MS.load(Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    SETTLED_WAIT
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsentError {
    /// Cingulate or the daemon could not be reached.
    Unavailable(String),
    /// Cingulate answered with a named refusal.
    Refused { code: String, message: String },
    /// The daemon refused the route because the asking scope has ended
    /// (`scope_not_live`, `scope_ended`). Cingulate settles the asks of an
    /// ended scope itself, so nothing sent under that scope can succeed.
    ScopeGone(String),
}

impl ConsentError {
    pub(crate) fn interrupted(&self) -> bool {
        match self {
            Self::Unavailable(_) => true,
            Self::Refused { code, .. } => code == "cancelled",
            Self::ScopeGone(_) => false,
        }
    }
}

pub(crate) struct ConsentBackoff(Duration);

impl Default for ConsentBackoff {
    fn default() -> Self {
        Self(Duration::from_millis(500))
    }
}

impl ConsentBackoff {
    pub(crate) async fn pause<T>(&mut self, stop: impl Fn() -> Option<T>) -> Option<T> {
        let delay = tokio::time::sleep(self.0);
        tokio::pin!(delay);
        self.0 = (self.0 * 2).min(Duration::from_secs(5));
        loop {
            if let Some(reason) = stop() {
                return Some(reason);
            }
            tokio::select! {
                _ = &mut delay => return stop(),
                _ = tokio::time::sleep(SIGNAL_POLL) => {}
            }
        }
    }
}

pub type ConsentFuture = Pin<Box<dyn Future<Output = Result<Value, ConsentError>> + Send>>;
pub type ConsentReceipt = Box<dyn FnOnce(Value) -> ConsentFuture + Send>;

/// One consent method sent under the asking route's scope.
#[derive(Clone, Debug)]
pub struct ConsentCall {
    pub scope: ScopeSelector,
    pub project_root: PathBuf,
    pub session: String,
    pub method: &'static str,
    pub params: Value,
    pub timeout: Duration,
}

impl ConsentCall {
    pub(crate) fn new(
        scope: ScopeSelector,
        project_root: PathBuf,
        session: String,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Self {
        Self {
            scope,
            project_root,
            session,
            method,
            params,
            timeout,
        }
    }
}

/// The outbound consent channel. Production talks to Cingulate over the
/// daemon; tests install a fake.
pub trait ConsentTransport: Send + Sync {
    fn call(&self, call: ConsentCall) -> ConsentFuture;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn offers_sandbox_escape(&self) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    fn supports_card_presence(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    fn supports_card_words(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    fn supports_folder_choice(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    fn supports_person_stopped(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    /// Whether Cingulate itself decides which everyday cards need a check.
    fn owns_card_check_setting(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    /// Whether Cingulate can write a late answer to a saved key's card into
    /// the chat.
    fn tells_late_answers(&self, _timeout: Duration) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    #[cfg(unix)]
    fn sandbox_escape_always(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        Box::pin(async { false })
    }

    fn sandbox_escape_partly_read(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        Box::pin(async { false })
    }

    fn sandbox_escape_command_note(&self) -> presence::CapabilityFuture {
        Box::pin(async { false })
    }

    /// Apply a reply before asynchronous transport cleanup can release or
    /// delay the held call. Simple transports have no separate cleanup phase.
    fn call_with_receipt(&self, call: ConsentCall, receipt: ConsentReceipt) -> ConsentFuture {
        let reply = self.call(call);
        Box::pin(async move { receipt(reply.await?).await })
    }

    fn withdraw_idle(&self, _id: String, _timeout: Duration) -> ConsentFuture {
        Box::pin(async {
            Err(ConsentError::Unavailable(
                "no idle withdrawal transport".into(),
            ))
        })
    }

    fn withdraw_idle_person_stopped(&self, id: String, timeout: Duration) -> ConsentFuture {
        self.withdraw_idle(id, timeout)
    }
}

static TRANSPORT: LazyLock<StdMutex<Option<Arc<dyn ConsentTransport>>>> =
    LazyLock::new(|| StdMutex::new(None));

#[cfg(any(test, feature = "test-hooks"))]
static TEST_TRANSPORT: LazyLock<StdMutex<Option<Arc<dyn ConsentTransport>>>> =
    LazyLock::new(|| StdMutex::new(None));

/// Serializes tests that change the process-wide consent transport or timing overrides.
#[cfg(any(test, feature = "test-hooks"))]
pub static CONSENT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(any(test, feature = "test-hooks"))]
pub struct TestTransportGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-hooks"))]
impl TestTransportGuard {
    pub async fn lock() -> Self {
        Self {
            _lock: CONSENT_TEST_LOCK.lock().await,
        }
    }

    #[cfg(test)]
    pub(super) fn blocking_lock() -> Self {
        Self {
            _lock: CONSENT_TEST_LOCK.blocking_lock(),
        }
    }

    #[cfg(test)]
    pub(super) fn install(&self, transport: Arc<dyn ConsentTransport>) {
        install_test_transport(Some(transport));
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl Drop for TestTransportGuard {
    fn drop(&mut self) {
        install_test_transport(None);
    }
}

/// Install the production transport for this process's daemon connection.
pub(super) fn install_subc_transport(connection_file: &Path, app: &aft_engine::context::App) {
    crate::secret::transport::install_connection_file(connection_file);
    let daemon = Arc::new(SubcConsentTransport::new(connection_file.to_path_buf()));
    app.install_provider_vault(aft_base::provider_vault::ProviderVault::new(
        Arc::new(provider_vault::ClaustrumSource::new(Arc::clone(&daemon))),
        tokio::runtime::Handle::current(),
    ));
    let transport: Arc<dyn ConsentTransport> = Arc::new(SharedSubcConsent(daemon));
    *TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&transport));
    super::secret_consent::install_subc_transport(transport);
}

#[path = "consent/provider_vault.rs"]
mod provider_vault;

#[cfg(test)]
#[path = "consent/runtime_tests.rs"]
mod runtime_tests;

/// Replace the test transport while holding `CONSENT_TEST_LOCK`. The module
/// loop's production install never overrides it.
#[cfg(any(test, feature = "test-hooks"))]
pub fn install_test_transport(transport: Option<Arc<dyn ConsentTransport>>) {
    *TEST_TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = transport;
}

pub fn transport() -> Option<Arc<dyn ConsentTransport>> {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let test = TEST_TRANSPORT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if test.is_some() {
            return test;
        }
    }
    TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(any(test, feature = "test-hooks"))]
static HOLD_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "test-hooks")]
pub fn set_hold_budget_for_test(budget: Option<Duration>) {
    HOLD_OVERRIDE_MS.store(
        budget.map_or(0, |budget| budget.as_millis().max(1) as u64),
        Ordering::SeqCst,
    );
}

/// How long a call is held for an answer before it ends with `access_pending`.
/// A tool that declares a reply budget is held for that budget, otherwise for
/// the shortest client transport deadline, less a margin to run the approved
/// call and deliver it, and never longer than 100 s.
pub fn hold_budget(declared_reply: Option<Duration>) -> Duration {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let ms = HOLD_OVERRIDE_MS.load(Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    declared_hold_budget(declared_reply)
}

pub fn declared_hold_budget(declared_reply: Option<Duration>) -> Duration {
    declared_reply
        .unwrap_or(UNDECLARED_REPLY_BUDGET)
        .saturating_sub(RERUN_MARGIN)
        .min(MAX_HOLD)
}

/// Production transport over the daemon's own authenticated subc connection,
/// as `reserved:aft`. The connection opens lazily and reopens after a failure.
/// All callers share it, so it is opened and used on `runtime` only, never on
/// the caller's: see [`Self::on_own_runtime`].
pub struct SubcConsentTransport {
    connection_file: PathBuf,
    runtime: tokio::runtime::Handle,
    pub consumer: tokio::sync::Mutex<Option<Arc<subc_client_rs::SubcConsumer>>>,
    pub routes: StdMutex<HashMap<ConsentRouteKey, ConsentRouteEntry>>,
}

// subc-client-rs 0.28.0 consumer.rs: RouteKey and ScopeKey include the bind
// identity and every selector field. Target, consumer identity, capabilities
// and role versions are fixed for this transport's consent opens.
#[derive(Clone, Hash, PartialEq, Eq)]
pub struct ConsentRouteKey {
    project_root: PathBuf,
    harness: String,
    session: String,
    scope_owner: String,
    scope_ref: String,
    scope_epoch: Option<u64>,
}

impl ConsentRouteKey {
    pub fn new(
        identity: &subc_protocol::BindIdentity,
        scope: &ScopeSelector,
        project_root: &Path,
    ) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            harness: identity.harness.clone(),
            session: identity.session.clone(),
            scope_owner: serde_json::to_string(&scope.owner)
                .unwrap_or_else(|_| format!("{:?}", scope.owner)),
            scope_ref: scope.scope_ref.clone(),
            scope_epoch: scope.scope_epoch,
        }
    }
}

#[derive(Default)]
pub struct ConsentRouteState {
    gate: tokio::sync::Mutex<()>,
    pub leases: StdMutex<HashMap<subc_client_rs::RouteHandle, usize>>,
}

#[derive(Default)]
pub struct ConsentRouteEntry {
    state: Arc<ConsentRouteState>,
    users: usize,
}

pub struct ConsentRouteIdentity {
    transport: Arc<SubcConsentTransport>,
    key: ConsentRouteKey,
    pub state: Arc<ConsentRouteState>,
}

impl Drop for ConsentRouteIdentity {
    fn drop(&mut self) {
        let mut routes = self
            .transport
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Queued opens retain the state too: removing it while a caller waits
        // would let a new caller use a different lock for the same cached handle.
        let entry = routes.get_mut(&self.key).expect("registered consent route");
        entry.users -= 1;
        if entry.users == 0 {
            routes.remove(&self.key);
        }
    }
}

struct ConsentRoute {
    consumer: Arc<subc_client_rs::SubcConsumer>,
    route: Option<(subc_client_rs::RouteHandle, ConsentRouteIdentity)>,
    runtime: tokio::runtime::Handle,
}

impl ConsentRoute {
    async fn close(&mut self) {
        if let Some((route, identity)) = self.route.take() {
            let consumer = Arc::clone(&self.consumer);
            // Finish decrement and close even if the consent call is cancelled.
            let _ = self
                .runtime
                .spawn(async move { identity.release_route(&consumer, route).await })
                .await;
        }
    }
}

impl Drop for ConsentRoute {
    fn drop(&mut self) {
        if let Some((route, identity)) = self.route.take() {
            let consumer = Arc::clone(&self.consumer);
            // A held consent.await can be cancelled when its asking route closes.
            self.runtime
                .spawn(async move { identity.release_route(&consumer, route).await });
        }
    }
}

impl SubcConsentTransport {
    /// Call this on a runtime that lives as long as the transport. The
    /// connection and everything that keeps it alive run there.
    pub fn new(connection_file: PathBuf) -> Self {
        Self {
            connection_file,
            runtime: tokio::runtime::Handle::current(),
            consumer: tokio::sync::Mutex::new(None),
            routes: StdMutex::new(HashMap::new()),
        }
    }

    /// Run `exchange` with the daemon on the transport's own runtime.
    ///
    /// The client library starts a connection's reader and writer on the
    /// runtime that opens it, and a later call can open it again when it was
    /// lost. A caller may be on a runtime that ends with one command, such as
    /// an ssh login's, and a connection opened there would stop answering
    /// everyone else.
    ///
    /// Dropping the returned future cancels the exchange: that frees the
    /// connection lock and closes a connection that was still being opened.
    async fn on_own_runtime<T: Send + 'static>(
        &self,
        exchange: impl Future<Output = Result<T, ConsentError>> + Send + 'static,
    ) -> Result<T, ConsentError> {
        let mut running = tokio::task::JoinSet::new();
        running.spawn_on(exchange, &self.runtime);
        match running.join_next().await {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(ConsentError::Unavailable(error.to_string())),
            None => unreachable!("the exchange was just started"),
        }
    }

    /// The shared connection, opened if there is none.
    async fn consumer(&self) -> Result<Arc<subc_client_rs::SubcConsumer>, ConsentError> {
        debug_assert_eq!(
            tokio::runtime::Handle::current().id(),
            self.runtime.id(),
            "the daemon connection must not depend on its caller's runtime"
        );
        let mut slot = self.consumer.lock().await;
        if let Some(consumer) = slot.as_ref() {
            return Ok(Arc::clone(consumer));
        }
        if !crate::subc::registration::module_consumer_allowed() {
            return Err(ConsentError::Unavailable(
                "the daemon has no subc module identity to ask with".into(),
            ));
        }
        let consumer = aft_base::registration::connect_consumer(
            "consent",
            &self.connection_file,
            subc_client_rs::ConsumerOptions::default(),
        )
        .await
        .map_err(|error| ConsentError::Unavailable(error.to_string()))?;
        let consumer = Arc::new(consumer);
        *slot = Some(Arc::clone(&consumer));
        Ok(consumer)
    }

    /// Cingulate's entry in the daemon's module list, as a list of at most one.
    /// `None` when the daemon gave no answer.
    async fn cingulate(self: &Arc<Self>) -> Option<Vec<subc_client_rs::CatalogEntry>> {
        let transport = Arc::clone(self);
        self.on_own_runtime(async move {
            let consumer = transport.consumer().await?;
            aft_base::protocol::module_list::listed_module(&consumer, CINGULATE_MODULE_ID)
                .await
                .map(Vec::from_iter)
                .map_err(|error| ConsentError::Unavailable(error.to_string()))
        })
        .await
        .ok()
    }

    async fn forget(&self, failed: &Arc<subc_client_rs::SubcConsumer>) {
        let mut slot = self.consumer.lock().await;
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, failed))
        {
            *slot = None;
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) async fn connect_for_registration_test(
    path: &Path,
) -> Result<Arc<subc_client_rs::SubcConsumer>, ConsentError> {
    SubcConsentTransport::new(path.to_path_buf())
        .consumer()
        .await
}

impl ConsentRouteIdentity {
    async fn release_route(
        &self,
        consumer: &subc_client_rs::SubcConsumer,
        route: subc_client_rs::RouteHandle,
    ) {
        let _gate = self.state.gate.lock().await;
        let last = {
            let mut leases = self
                .state
                .leases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(users) = leases.get_mut(&route) {
                *users -= 1;
                if *users == 0 {
                    leases.remove(&route);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if last {
            let _ = consumer
                .close_handle(&route, subc_client_rs::CloseRouteOptions::default())
                .await;
        }
    }
}

impl SubcConsentTransport {
    pub fn route_identity(self: &Arc<Self>, key: ConsentRouteKey) -> ConsentRouteIdentity {
        let mut routes = self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = routes.entry(key.clone()).or_default();
        entry.users += 1;
        ConsentRouteIdentity {
            transport: Arc::clone(self),
            key,
            state: Arc::clone(&entry.state),
        }
    }

    pub async fn send(self: Arc<Self>, call: ConsentCall) -> Result<Value, ConsentError> {
        self.send_with_receipt(call, None).await
    }

    pub async fn send_with_receipt(
        self: Arc<Self>,
        call: ConsentCall,
        receipt: Option<ConsentReceipt>,
    ) -> Result<Value, ConsentError> {
        let (result, mut lease) = self
            .on_own_runtime(Arc::clone(&self).exchange(call))
            .await?;
        // A settled scope answer must be durable before closing the route:
        // close_handle can wait while another tool is already checking access.
        let result = match (result, receipt) {
            (Ok(record), Some(receipt)) => receipt(record).await,
            (result, _) => result,
        };
        lease.close().await;
        result
    }

    /// Open the call's route and send its request. The outer error means that no
    /// route was opened; otherwise the answer comes with the route it came on.
    async fn exchange(
        self: Arc<Self>,
        call: ConsentCall,
    ) -> Result<(Result<Value, ConsentError>, ConsentRoute), ConsentError> {
        use subc_client_rs::{CallError, CallOptions};
        let body = encode(call.method, &call.params)?;
        let consumer = self.consumer().await?;
        let identity = subc_protocol::BindIdentity::new("aft-consent", call.session.clone());
        let options = CallOptions {
            timeout: call.timeout,
            route_retry_deadline: call.timeout,
            ..CallOptions::default()
        };
        // A refused scoped open is never retried unscoped: the daemon stamps
        // the asking route's scope onto Cingulate's route, and Cingulate reads
        // the asker and its head from that stamp.
        // The SDK may return the same cached handle for overlapping calls with
        // the same scope stamp. Lease it until the last call settles, then close
        // immediately rather than leaving an idle consent route in the daemon.
        let route_identity = self.route_identity(ConsentRouteKey::new(
            &identity,
            &call.scope,
            &call.project_root,
        ));
        let gate = route_identity.state.gate.lock().await;
        let route = match consumer
            .open_route_scoped(
                RouteTarget::ManagementSurface {
                    module_id: CINGULATE_MODULE_ID.into(),
                },
                identity,
                call.scope.clone(),
                options,
            )
            .await
        {
            Ok(route) => route,
            Err(CallError::Module(body)) => {
                return Err(ConsentError::Refused {
                    code: body.code,
                    message: body.message,
                })
            }
            Err(error)
                if error.route_open_refusal().is_some_and(|body| {
                    body.code == subc_protocol::error_codes::SCOPE_NOT_LIVE
                        || body.code == subc_protocol::error_codes::SCOPE_ENDED
                }) =>
            {
                return Err(ConsentError::ScopeGone(error.to_string()));
            }
            Err(error) => {
                drop(gate);
                self.forget(&consumer).await;
                return Err(ConsentError::Unavailable(error.to_string()));
            }
        };
        *route_identity
            .state
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(route)
            .or_default() += 1;
        drop(gate);
        let lease = ConsentRoute {
            consumer: Arc::clone(&consumer),
            route: Some((route, route_identity)),
            runtime: self.runtime.clone(),
        };
        let options = CallOptions {
            timeout: call.timeout,
            ..CallOptions::default()
        };
        let reply = consumer.request(&route, body, options).await;
        let reply = match reply {
            Err(error @ CallError::RouteDead(_))
                if matches!(call.method, "consent.await" | "consent.get") =>
            {
                return Ok((Err(ConsentError::Unavailable(error.to_string())), lease));
            }
            reply => reply,
        };
        let result = match reply.map_err(aft_base::protocol::preserve_module_call_error) {
            Ok(bytes) => decode_result(&bytes),
            Err(CallError::Module(body)) => Err(ConsentError::Refused {
                code: body.code,
                message: body.message,
            }),
            Err(error) => {
                self.forget(&consumer).await;
                Err(ConsentError::Unavailable(error.to_string()))
            }
        };
        Ok((result, lease))
    }
}

/// Copy of `value` whose object keys are in sorted order at every level. The
/// crate builds JSON with insertion-ordered maps, and Cingulate's contract
/// vectors are written with sorted keys.
fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted_keys(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// The request envelope for one consent method: `{"method", "params"}`, compact,
/// with sorted keys. Cingulate refuses envelopes over its size cap, so an
/// oversized one is refused here by the same name instead of being sent.
pub fn encode(method: &str, params: &Value) -> Result<Vec<u8>, ConsentError> {
    let body = serde_json::to_vec(&sorted_keys(&json!({"method": method, "params": params})))
        .map_err(|error| ConsentError::Unavailable(error.to_string()))?;
    if body.len() > MAX_ENVELOPE_BYTES {
        return Err(ConsentError::Refused {
            code: "elicitation_request_too_large".into(),
            message: format!("consent envelope exceeds {MAX_ENVELOPE_BYTES} bytes"),
        });
    }
    Ok(body)
}

/// The `result` of a reply envelope `{"result": ...}`. Refusals never arrive
/// here: Cingulate sends them as module error frames.
pub fn decode_result(bytes: &[u8]) -> Result<Value, ConsentError> {
    let envelope: Value = serde_json::from_slice(bytes)
        .map_err(|_| ConsentError::Unavailable("cingulate's reply was not JSON".into()))?;
    match envelope {
        Value::Object(mut object) if object.len() == 1 && object.contains_key("result") => {
            Ok(object.remove("result").expect("result is present"))
        }
        _ => Err(ConsentError::Unavailable(
            "cingulate's reply is not a {result} envelope".into(),
        )),
    }
}

/// The installed handle: one shared connection state for every consent call.
struct SharedSubcConsent(Arc<SubcConsentTransport>);

impl SharedSubcConsent {
    fn sandbox_escape_claim(&self, capability: &'static str) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            transport.cingulate().await.is_some_and(|listed| {
                listed.iter().any(|module| {
                    module.is_running()
                        && module.capabilities.as_ref().is_some_and(|caps| {
                            caps.provides.iter().any(|claim| claim == capability)
                        })
                })
            })
        })
    }

    fn claims(
        &self,
        claim: &'static presence::Claim,
        timeout: Duration,
    ) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            if let Some(listed) = claim.watched() {
                return listed;
            }
            let listed = tokio::time::timeout(timeout, transport.cingulate())
                .await
                .ok()
                .flatten();
            claim.unwatched(listed.as_deref())
        })
    }
}

impl ConsentTransport for SharedSubcConsent {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        Box::pin(Arc::clone(&self.0).send(call))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn offers_sandbox_escape(&self) -> presence::CapabilityFuture {
        let transport = self.0.clone();
        Box::pin(async move {
            use subc_protocol::manifest::ProviderRole;
            transport.cingulate().await.is_some_and(|listed| {
                listed.iter().any(|entry| {
                    aft_base::protocol::catalog_presence::is_present(entry)
                        && entry.roles.iter().any(|role| {
                            matches!(role, ProviderRole::ManagementSurface { operations, .. }
                                if operations.iter().any(|operation| operation.name == "consent.request"))
                        })
                })
            })
        })
    }

    fn supports_card_presence(&self, timeout: Duration) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            tokio::time::timeout(timeout, transport.cingulate())
                .await
                .ok()
                .flatten()
                .is_some_and(|listed| {
                    listed.iter().any(|module| {
                        module.capabilities.as_ref().is_some_and(|capabilities| {
                            capabilities
                                .provides
                                .iter()
                                .any(|name| name == presence::CAPABILITY)
                        })
                    })
                })
        })
    }

    fn owns_card_check_setting(&self, timeout: Duration) -> presence::CapabilityFuture {
        self.claims(&presence::SETTING, timeout)
    }

    fn supports_card_words(&self, timeout: Duration) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            tokio::time::timeout(timeout, transport.cingulate())
                .await
                .ok()
                .flatten()
                .as_deref()
                .is_some_and(card_words::advertised)
        })
    }

    fn tells_late_answers(&self, timeout: Duration) -> presence::CapabilityFuture {
        self.claims(&presence::LATE_ANSWERS, timeout)
    }

    fn supports_folder_choice(&self, timeout: Duration) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            tokio::time::timeout(timeout, transport.cingulate())
                .await
                .ok()
                .flatten()
                .as_deref()
                .is_some_and(folder_choice::advertised)
        })
    }

    fn supports_person_stopped(&self, timeout: Duration) -> presence::CapabilityFuture {
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            tokio::time::timeout(timeout, transport.cingulate())
                .await
                .ok()
                .flatten()
                .as_deref()
                .is_some_and(person_stop::advertised)
        })
    }

    fn call_with_receipt(&self, call: ConsentCall, receipt: ConsentReceipt) -> ConsentFuture {
        Box::pin(Arc::clone(&self.0).send_with_receipt(call, Some(receipt)))
    }

    #[cfg(unix)]
    fn sandbox_escape_always(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        self.sandbox_escape_claim(sandbox_escape::ALWAYS_CAPABILITY)
    }

    fn sandbox_escape_partly_read(&self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
        self.sandbox_escape_claim(sandbox_escape::PARTLY_READ_CAPABILITY)
    }

    fn sandbox_escape_command_note(&self) -> presence::CapabilityFuture {
        self.sandbox_escape_claim(sandbox_escape::COMMAND_NOTE_CAPABILITY)
    }

    fn withdraw_idle(&self, id: String, timeout: Duration) -> ConsentFuture {
        self.withdraw_idle_with_reason(id, timeout, false)
    }

    fn withdraw_idle_person_stopped(&self, id: String, timeout: Duration) -> ConsentFuture {
        self.withdraw_idle_with_reason(id, timeout, true)
    }
}

impl SharedSubcConsent {
    fn withdraw_idle_with_reason(
        &self,
        id: String,
        timeout: Duration,
        person_stopped: bool,
    ) -> ConsentFuture {
        let this = Self(Arc::clone(&self.0));
        let transport = Arc::clone(&self.0);
        Box::pin(async move {
            let params = person_stop::params(&this, &id, person_stopped, timeout).await;
            transport
                .on_own_runtime(expiry::withdraw_on_own_route(
                    Arc::clone(&transport),
                    params,
                    timeout,
                ))
                .await
        })
    }
}

/// The capability a tool response asks Cingulate for, when the in-process
/// access check refused with the internal ask code.
pub(super) fn requested_ask(response: &Response) -> Option<AccessGrant> {
    if response.success
        || response.data.get("code").and_then(Value::as_str)
            != Some(crate::access_policy::ACCESS_ASK_REQUIRED)
        // A delete batch that changed files owes its partial result. Replaying
        // it as if it only performed a permission check can delete more files.
        || response.data["deleted"].as_array().is_some_and(|paths| !paths.is_empty())
    {
        return None;
    }
    serde_json::from_value(response.data.get("ask")?.clone()).ok()
}

trait PermissionDisplay {
    fn path(&self) -> &Path;
    fn operation(&self) -> &'static str;
}

impl PermissionDisplay for Permission {
    fn path(&self) -> &Path {
        match self {
            Self::File(grant) => &grant.path,
            Self::Shell { cwd, .. } | Self::SandboxEscape { cwd, .. } => cwd,
        }
    }

    fn operation(&self) -> &'static str {
        match self {
            Self::File(grant) => operation_name(grant.operation),
            Self::Shell { .. } | Self::SandboxEscape { .. } => "exec",
        }
    }
}

fn requested_permission(call: &HeldCall, response: &Response) -> Option<Permission> {
    if let Some(escape) = sandbox_escape::requested_permission(response) {
        return Some(escape);
    }
    if let Some(grant) = requested_ask(response) {
        return Some(Permission::File(grant));
    }
    let worker_escape = access_grants::alfonso_worker(&call.identity)
        && sandbox_escape::argument(&call.arguments).is_some();
    #[cfg(unix)]
    let program_input = call
        .arguments
        .get("params")
        .unwrap_or(&call.arguments)
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(aft_engine::local_secret::password_approval::is_input_command);
    #[cfg(not(unix))]
    let program_input = false;
    if (call.identity.run_owner.is_none() && !worker_escape && !program_input)
        || !matches!(call.tool.as_str(), "bash" | "powershell")
        || response.data["code"] != crate::protocol::ERROR_PERMISSION_REQUIRED
    {
        return None;
    }
    let plan = super::bash::prepare_bash_elicitation_plan(
        &call.arguments,
        &call.identity.project_root,
        worker_escape || matches!(call.identity.trust, BindTrust::Untrusted),
    )
    .ok()?;
    let asks = response.data.get("asks")?.as_array()?;
    let mut permissions = Vec::new();
    for ask in asks {
        let ask: crate::bash_permissions::PermissionAsk =
            serde_json::from_value(ask.clone()).ok()?;
        permissions.extend(super::bash::permission_grants_for_retry(&[ask]));
    }
    if permissions.is_empty() {
        return None;
    }
    let args = call.arguments.get("params").unwrap_or(&call.arguments);
    let cwd = args
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| call.identity.project_root.clone());
    let cwd = if cwd.is_absolute() {
        cwd
    } else {
        call.identity.project_root.join(cwd)
    };
    Some(Permission::Shell {
        command: plan.command,
        cwd,
        permissions,
    })
}

/// Calls currently held on each route, so a route close can withdraw their asks.
pub static HELD: LazyLock<StdMutex<HashMap<RouteChannel, Vec<Arc<AtomicBool>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Marks one held call on its route for the length of the hold.
pub struct RouteHold {
    route: RouteChannel,
    closed: Arc<AtomicBool>,
}

impl RouteHold {
    pub fn new(route: RouteChannel) -> Self {
        let closed = Arc::new(AtomicBool::new(false));
        HELD.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(route)
            .or_default()
            .push(Arc::clone(&closed));
        Self { route, closed }
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(super) fn for_call(call: &HeldCall) -> Self {
        if call.ledger_key.is_some() && call.identity.reply_custody() {
            // A custody hold lasts until its ordinary expiry or an explicit
            // stop, withdrawal, or scope end, not until the carrier rebinds.
            Self {
                route: call.route,
                closed: Arc::new(AtomicBool::new(false)),
            }
        } else {
            Self::new(call.route)
        }
    }
}

impl Drop for RouteHold {
    fn drop(&mut self) {
        let mut held = HELD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flags) = held.get_mut(&self.route) {
            flags.retain(|flag| !Arc::ptr_eq(flag, &self.closed));
            if flags.is_empty() {
                held.remove(&self.route);
            }
        }
    }
}

/// The consumer closed `route` (a Goodbye, not a transport drop or a
/// higher-epoch rebind): every call held on it withdraws its ask.
pub fn note_route_closed(route: RouteChannel) {
    if let Some(flags) = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&route)
    {
        for flag in flags {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// A consent ask that is still waiting for Cingulate, registered before sending
/// `consent.request` and removed when its last overlapping hold ends.
/// A folder (`allow_scope`) grant that truly covers one of these asks withdraws
/// its card so the phone no longer shows it, and the waiting call runs without
/// needing a second answer. Both sides already carry canonical policy
/// identities (`policy_path` on insert and on the ask), so the coverage check
/// below compares them the same way the grant check does.
#[derive(Clone)]
pub struct LiveCoverable {
    key: AskKey,
    session: String,
    harness: String,
    grant_scope: crate::db::access_grants::ScopeKey,
    operation: AccessOperation,
    path: PathBuf,
    elicitation: Option<String>,
    covering: Option<CoveringGrant>,
    holds: usize,
    selector: ScopeSelector,
    project_root: PathBuf,
}

#[derive(Clone)]
struct CoveringGrant {
    grant: AccessGrant,
    elicitation: String,
}

// A persisted call key can be reused by another session. Share overlapping
// holds only within one session, which is also the principal for withdrawal.
pub type LiveCoverKey = (String, String);

pub static LIVE_COVERABLE: LazyLock<StdMutex<HashMap<LiveCoverKey, LiveCoverable>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Removes the live entry when its last overlapping hold ends, on every return path.
struct LiveCoverGuard {
    key: LiveCoverKey,
}

impl LiveCoverGuard {
    fn record_elicitation(&self, elicitation: &str) -> Option<(LiveCoverable, CoveringGrant)> {
        let mut live = LIVE_COVERABLE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let covered = live.get_mut(&self.key)?;
        covered.elicitation = Some(elicitation.to_owned());
        // The folder grant may have scanned this request while its reply was
        // still in flight. Publishing the id and taking that deferred withdraw
        // share the scan's lock, so neither ordering can miss the card.
        let covering = covered.covering.take()?;
        Some((covered.clone(), covering))
    }
}

impl Drop for LiveCoverGuard {
    fn drop(&mut self) {
        let mut live = LIVE_COVERABLE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(covered) = live.get_mut(&self.key) {
            covered.holds -= 1;
            if covered.holds == 0 {
                live.remove(&self.key);
            }
        }
    }
}

fn track_live_coverable(call: &HeldCall, prep: &Prepared) -> LiveCoverGuard {
    let key = (prep.call_key.clone(), call.identity.session.clone());
    let Some(grant) = prep.grant.file() else {
        return LiveCoverGuard { key };
    };
    let mut live = LIVE_COVERABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    live.entry(key.clone())
        .and_modify(|covered| covered.holds += 1)
        .or_insert_with(|| LiveCoverable {
            key: prep.key.clone(),
            session: call.identity.session.clone(),
            harness: call.identity.harness.clone(),
            grant_scope: access_grants::policy_scope_key(&call.identity),
            operation: grant.operation,
            path: grant.path.clone(),
            elicitation: None,
            covering: None,
            holds: 1,
            selector: prep.selector.clone(),
            project_root: call.identity.project_root.clone(),
        });
    LiveCoverGuard { key }
}

/// One info line per withdrawn ask, naming the grant that covered it. The
/// covering grant's path is logged as a hash, like every other consent grant
/// line, so no raw path leaves the daemon in logs.
pub fn log_covered_withdrawn(
    session: &str,
    harness: &str,
    withdrawn: &str,
    covering_ask: &str,
    grant: &AccessGrant,
) {
    if !crate::logging::slog_info_enabled(module_path!()) {
        return;
    }
    let path_hash = cortexkit_role_tool_provider::catalog::composition_digest(&json!(grant.path))
        .expect("canonical consent path is JSON");
    let kind = match grant.kind {
        GrantKind::File => "file",
        GrantKind::Subtree => "subtree",
    };
    crate::log_ctx::with_issuer(session.to_owned(), harness, || {
        crate::slog_info!("consent covering grant withdrew covered ask ask={withdrawn} covered_by={covering_ask} kind={kind} path_hash={path_hash:.12}");
    });
}

/// Called by the blocking grant application after commit, so dropping the held
/// call's receipt cannot cancel the sweep for a grant that was already saved.
fn start_covered_ask_sweep(
    identity: &RouteIdentity,
    grant: &AccessGrant,
    key: &AskKey,
    elicitation: &str,
) -> Option<tokio::task::JoinHandle<()>> {
    if grant.kind != GrantKind::Subtree {
        return None;
    }
    let grant_scope = access_grants::policy_scope_key(identity);
    let key = key.clone();
    let covering = CoveringGrant {
        grant: grant.clone(),
        elicitation: elicitation.to_owned(),
    };
    Some(tokio::spawn(async move {
        settle_covered_asks(&grant_scope, &key, &covering).await;
    }))
}

/// A folder grant covers other live asks with the same asking scope, saved
/// grant scope and operation kind, and a path inside the granted subtree.
/// Sessions can share a saved grant, but each withdraw uses the covered ask's
/// own scope owner, ref, epoch and session so Cingulate sees who filed it.
///
/// When the withdraw reports the ask was already settled (the user answered it
/// at the same moment), the recorded outcome is left for its own waiting call
/// to apply; nothing is assumed and nothing is logged as withdrawn. An
/// `elicitation_not_found` or `elicitation_not_owner` refusal likewise leaves
/// the ask untouched so it stays pending.
async fn settle_covered_asks(
    grant_scope: &crate::db::access_grants::ScopeKey,
    covering_key: &AskKey,
    covering: &CoveringGrant,
) {
    let ready = {
        let mut live = LIVE_COVERABLE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ready = Vec::new();
        for covered in live.values_mut() {
            if covered.elicitation.as_deref() == Some(covering.elicitation.as_str())
                || covered.key == *covering_key
                || covered.key.scope != covering_key.scope
                || covered.grant_scope != *grant_scope
                || covered.operation != covering.grant.operation
            {
                continue;
            }
            // Both paths are canonical policy identities, so `covers` compares
            // them exactly as the grant check does.
            if !covering.grant.covers(covered.operation, &covered.path) {
                continue;
            }
            if covered.elicitation.is_some() {
                ready.push(covered.clone());
            } else {
                // The card can already be visible on the phone even though
                // its request reply has not delivered the id to AFT yet.
                covered.covering = Some(covering.clone());
            }
        }
        ready
    };
    for covered in ready {
        withdraw_covered_ask(&covered, covering).await;
    }
}

async fn withdraw_covered_ask(covered: &LiveCoverable, covering: &CoveringGrant) {
    let Some(elicitation) = covered.elicitation.as_deref() else {
        return;
    };
    let Some(transport) = transport() else {
        return;
    };
    let withdraw = ConsentCall {
        scope: covered.selector.clone(),
        project_root: covered.project_root.clone(),
        session: covered.session.clone(),
        method: "consent.withdraw",
        params: json!({"elicitation_id": elicitation}),
        timeout: UNARY_TIMEOUT,
    };
    match transport.call(withdraw).await {
        Ok(record) => match decode_record(&record) {
            Ok(Settlement::Refused(code)) if code == "access_withdrawn" => {
                log_covered_withdrawn(
                    &covered.session,
                    &covered.harness,
                    elicitation,
                    &covering.elicitation,
                    &covering.grant,
                );
            }
            // Already settled: its own waiting call applies that real
            // answer through its own `consent.await`. Anything else
            // (including a pending record, which a withdraw never
            // returns) leaves the ask alone.
            _ => {}
        },
        // Any withdrawal error leaves the local ask pending and untouched.
        Err(_) => {}
    }
}

/// A waiting call whose card was withdrawn because a folder grant now covers
/// it runs with that covering authority instead of answering `access_withdrawn`.
/// Claims the call's own pending file (already inside the stored subtree) so
/// the rerun owns exactly one approval, like any other allowed call.
async fn try_apply_covering_grant(
    call: &HeldCall,
    prep: &Prepared,
    retry_after_deadline: Arc<AtomicBool>,
    elicitation: &str,
) -> Option<Hold> {
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return None;
    };
    let Some(db) = ctx.db() else {
        return None;
    };
    let identity = call.identity.clone();
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    let pending = prep.grant.file()?.clone();
    let covered: bool = tokio::task::spawn_blocking(move || {
        let conn = db.lock().ok()?;
        let scope = access_grants::policy_scope_key(&identity);
        let rows = crate::db::access_grants::list_for_policy(
            &conn,
            &scope,
            ctx.grant_revoke_gate().hold_person(),
            |_| false,
        )
        .ok()?;
        Some(rows.grants.into_iter().any(|grant| {
            grant.operation == pending.operation && grant.covers(pending.operation, &pending.path)
        }))
    })
    .await
    .ok()??;
    if !covered {
        return None;
    }
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return None;
    };
    let Some(db) = ctx.db() else {
        return None;
    };
    let holder = asks::new_holder();
    let key_clone = key.clone();
    let call_key_clone = call_key.clone();
    let holder_clone = holder.clone();
    let db_for_claim = Arc::clone(&db);
    let identity = call.identity.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let conn = db_for_claim.lock().ok()?;
        let claim = || -> rusqlite::Result<_> {
            let tx = rusqlite::Transaction::new_unchecked(
                &conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let (applied, journal) = if approval_origin_ended(&tx, &identity, &key_clone.scope)? {
                asks::discard(&tx, &key_clone)?;
                (Applied::Withdrawn, None)
            } else {
                match asks::claim_in_transaction(&tx, &key_clone, &call_key_clone, &holder_clone)? {
                    Some(claimed) => (Applied::Run(claimed.approved), claimed.journal),
                    None => (Applied::NotClaimed, None),
                }
            };
            tx.commit()?;
            Ok((applied, journal))
        };
        let stamp = identity.scope.as_ref()?;
        let live_claim = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(claim),
            None => Some(claim()),
        };
        let result = ctx
            .bash_background()
            .with_live_scope(stamp, live_claim)
            .flatten()
            .unwrap_or(Ok((Applied::Withdrawn, None)));
        drop(conn);
        let (applied, journal) = result.ok()?;
        crate::db::store_journal::append(journal);
        Some(applied)
    })
    .await
    .ok()
    .flatten();
    let once = match joined {
        Some(Applied::Run(once)) => once,
        Some(Applied::Withdrawn) => {
            return Some(Hold::Answer(refused_answer(
                call,
                &prep.grant,
                "access_withdrawn",
                None,
            )))
        }
        Some(Applied::NotClaimed) => return Some(Hold::Answer(retry_answer(call, &prep.grant))),
        _ => return None,
    };
    let claim = Arc::new(ClaimedAsk {
        db: Arc::clone(&db),
        key,
        holder,
        armed: AtomicBool::new(true),
        retry_after_deadline,
        original: None,
        elicitation: elicitation.to_owned(),
    });
    log_consent(
        &call.identity.session,
        &call.identity.harness,
        ConsentEvent::CoveredByGrant,
        elicitation,
        &prep.grant,
    );
    Some(Hold::Run {
        once,
        claim: Some(claim),
        approval_key: prep.call_key.clone(),
        escape_run_once: false,
        saved_folder: None,
    })
}

/// The parts of a held call the consent flow reads.
#[derive(Clone)]
pub struct HeldCall {
    pub reply_deadline: Instant,
    pub identity: RouteIdentity,
    pub tool: String,
    pub arguments: Value,
    pub request_id: String,
    pub executor: Arc<Executor>,
    pub route: RouteChannel,
    pub corr: u64,
    pub active: ActiveToolCalls,
    pub connection_cancel: PersistentCancelSignal,
    pub drain: drain::ModuleDrainWindow,
    pub ledger_key: Option<crate::db::call_ledger::Key>,
    pub shell_claim: Option<Arc<drain::BashCallClaim>>,
}

pub(super) async fn persist_permission_hold(call: &HeldCall) -> Result<(), String> {
    let Some(key) = call.ledger_key.clone() else {
        return Ok(());
    };
    let body = held_frame(PROTOCOL_VERSION, call.route, call.corr, control_flags())
        .map_err(|error| error.to_string())?
        .frame
        .body;
    let include_structured = !matches!(call.identity.trust, BindTrust::Untrusted);
    with_db(call, move |conn, _| {
        if crate::db::call_ledger::hold_permission(conn, &key, &body, include_structured)? {
            Ok(())
        } else {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    })
    .await
}

/// What a held call does after its ask was handled.
pub enum Hold {
    /// Run the call again with these capabilities. `claim` owns call-bound
    /// approvals until the call finishes; saved scope grants need no claim.
    Run {
        once: Vec<Permission>,
        claim: Option<Arc<ClaimedAsk>>,
        approval_key: String,
        escape_run_once: bool,
        saved_folder: Option<PathBuf>,
    },
    /// End the call with this response.
    Answer(Response),
    /// An overlapping call owns the one-time approval; reuse its result only.
    Shared((Response, Option<String>)),
    /// The card can't be used or sent as it was saved; ask again with a fresh key.
    Refile(Permission),
    /// Cingulate refused to read the card with `code`, because it doesn't know
    /// the card any more. The ask is still saved, so asking again files it anew.
    Lost {
        grant: Permission,
        code: String,
        message: String,
    },
    /// Nobody waits for this call any more (cancelled, route closed, transport
    /// gone); the caller sends nothing.
    Abandoned,
}

#[derive(Clone)]
struct SharedReply {
    success: bool,
    data: Value,
    text: Option<String>,
}

/// Tracks only overlapping dispatches, not a cache of reusable approvals.
pub struct SettlementFlight {
    root: PathBuf,
    session: String,
    binding: Value,
    pub key: AskKey,
    member: Arc<()>,
    group: Arc<SettlementGroup>,
    route: RouteChannel,
    corr: u64,
    person_stopped: AtomicBool,
    executor: std::sync::Weak<Executor>,
}

/// Members retain the result while they overlap, even after its publisher exits.
/// The owner token identifies the only publisher without retaining its flight.
struct SettlementGroup {
    owner: StdMutex<Option<Arc<()>>>,
    settled: AtomicBool,
    done: tokio::sync::watch::Sender<Option<Option<SharedReply>>>,
}

static SETTLEMENT_FLIGHTS: LazyLock<StdMutex<Vec<std::sync::Weak<SettlementFlight>>>> =
    LazyLock::new(|| StdMutex::new(Vec::new()));

pub struct SettlementOwner(pub Arc<SettlementFlight>);

impl SettlementOwner {
    pub fn new(call: &HeldCall) -> Self {
        let mut flight = SettlementFlight {
            root: call.identity.root.clone().into(),
            session: call.identity.session.clone(),
            binding: serde_json::to_value(&call.identity.scope).expect("scope stamp is JSON"),
            key: AskKey {
                scope: access_grants::scope_key(&call.identity),
                args_hash: args_hash(&call.identity, &call.tool, &call.arguments),
            },
            member: Arc::new(()),
            route: call.route,
            corr: call.corr,
            person_stopped: AtomicBool::new(false),
            executor: Arc::downgrade(&call.executor),
            group: Arc::new(SettlementGroup {
                owner: StdMutex::new(None),
                settled: AtomicBool::new(false),
                done: tokio::sync::watch::channel(None).0,
            }),
        };
        let mut flights = SETTLEMENT_FLIGHTS.lock().unwrap();
        let retain_overlap = true;
        #[cfg(any(test, feature = "test-hooks"))]
        let retain_overlap =
            retain_overlap && test_hooks::SETTLED_GROUP_RETENTION_ENABLED.load(Ordering::SeqCst);
        if retain_overlap {
            if let Some(other) = flights
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .find(|other| {
                    other.root == flight.root
                        && other.session == flight.session
                        && other.binding == flight.binding
                        && other.key == flight.key
                    // A published group belongs to calls that overlapped it; a call that
                    // arrives after publication needs its own approval.
                    && other.group.done.borrow().is_none()
                })
            {
                // Join before either receipt arrives. Looking up only settled
                // flights can miss a publisher that already returned and dropped.
                flight.group = Arc::clone(&other.group);
            }
        }
        let flight = Arc::new(flight);
        flights.push(Arc::downgrade(&flight));
        Self(flight)
    }

    fn complete(&self, result: &Option<(Response, Option<String>)>) {
        if !self.0.owns_group() {
            return;
        }
        self.0
            .group
            .done
            .send_replace(Some(result.as_ref().map(|(response, text)| SharedReply {
                success: response.success,
                data: response.data.clone(),
                text: text.clone(),
            })));
    }
}

impl Drop for SettlementOwner {
    fn drop(&mut self) {
        if self.0.owns_group() && self.0.group.done.borrow().is_none() {
            self.0.group.done.send_replace(Some(None));
        }
        SETTLEMENT_FLIGHTS.lock().unwrap().retain(|flight| {
            flight
                .upgrade()
                .is_some_and(|flight| !Arc::ptr_eq(&flight, &self.0))
        });
    }
}

impl SettlementFlight {
    fn owns_group(&self) -> bool {
        self.group
            .owner
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.member))
    }

    /// Elect one application owner even if two open awaits receive the answer.
    fn other_settled(self: &Arc<Self>, receiving: bool) -> Option<Arc<SettlementGroup>> {
        #[cfg(any(test, feature = "test-hooks"))]
        if !test_hooks::SETTLED_JOIN_ENABLED.load(Ordering::SeqCst) {
            return None;
        }
        let mut owner = self.group.owner.lock().unwrap();
        if let Some(publisher) = owner.as_ref() {
            if !Arc::ptr_eq(publisher, &self.member) {
                return (receiving
                    || self.group.settled.load(Ordering::SeqCst)
                    || self.group.done.borrow().is_some())
                .then(|| Arc::clone(&self.group));
            }
        } else if receiving {
            *owner = Some(Arc::clone(&self.member));
        }
        if receiving {
            self.group.settled.store(true, Ordering::SeqCst);
        }
        None
    }
}

impl SettlementGroup {
    async fn result(
        &self,
        call: &HeldCall,
        grant: &Permission,
        route_hold: &RouteHold,
    ) -> Option<(Response, Option<String>)> {
        let mut done = self.done.subscribe();
        #[cfg(any(test, feature = "test-hooks"))]
        test_hooks::settled_waiter_joined();
        let wait = settled_wait_budget().min(
            call.reply_deadline
                .saturating_duration_since(Instant::now()),
        );
        let waiting = tokio::time::timeout(wait, async {
            loop {
                if let Some(result) = done.borrow_and_update().clone() {
                    break result;
                }
                if done.changed().await.is_err() {
                    break None;
                }
            }
        });
        tokio::pin!(waiting);
        let result = loop {
            tokio::select! {
                result = &mut waiting => break result,
                _ = tokio::time::sleep(SIGNAL_POLL) => match stop_signal(call, route_hold) {
                    Some(Stop::Detach | Stop::Withdraw) => return None,
                    Some(Stop::RunEnded) => return Some((refused_answer(call, grant, "access_withdrawn", None), None)),
                    None => {}
                }
            }
        };
        match result {
            Ok(Some(reply)) => Some((
                Response {
                    id: call.request_id.clone(),
                    success: reply.success,
                    data: reply.data,
                    notices: Default::default(),
                },
                reply.text,
            )),
            _ => {
                crate::log_ctx::with_issuer(
                    call.identity.session.clone(),
                    &call.identity.harness,
                    || {
                        crate::slog_warn!("consent settled result wait ended without completion");
                    },
                );
                Some((retry_answer(call, grant), None))
            }
        }
    }
}

/// Keep ownership of an approval from the blocking claim through its rerun.
/// An unused claim is consumed, unless `retry_after_deadline` is set: hold expiry
/// and cancellation return a one-time answer to its original ask, so an
/// identical retry does not need approval again.
pub struct ClaimedAsk {
    db: Arc<crate::db::DbMutex>,
    key: AskKey,
    holder: String,
    armed: AtomicBool,
    retry_after_deadline: Arc<AtomicBool>,
    original: Option<Prepared>,
    elicitation: String,
}

impl ClaimedAsk {
    fn cleanup(&self) -> impl FnOnce() + Send + 'static {
        let db = Arc::clone(&self.db);
        let key = self.key.clone();
        let holder = self.holder.clone();
        let original = self.original.clone();
        let elicitation = self.elicitation.clone();
        let retry = self.retry_after_deadline.load(Ordering::SeqCst);
        move || match db.lock() {
            Ok(conn) => {
                let cleaned = match original.filter(|_| retry) {
                    Some(original) => asks::release_claim(
                        &conn,
                        &key,
                        &holder,
                        &original.call_key,
                        Some(&elicitation),
                        &sandbox_escape::stored_request(&original.request, None),
                        &original.grant,
                    )
                    .and_then(|released| {
                        if released {
                            asks::leave(&conn, &key, &original.call_key, expiry::wall_now())?;
                        }
                        Ok(released)
                    })
                    .map(|released| (released, None)),
                    None => asks::consume_committed(&conn, &key, &holder),
                };
                drop(conn);
                match cleaned {
                    Ok((_, journal)) => crate::db::store_journal::append(journal),
                    Err(error) => crate::slog_warn!("consent approval cleanup failed: {error}"),
                }
            }
            Err(_) => crate::slog_warn!("consent approval cleanup failed: database mutex poisoned"),
        }
    }

    async fn clear(self: Arc<Self>) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.retry_after_deadline.store(false, Ordering::SeqCst);
            // The cleanup task outlives this await if its caller is cancelled.
            if let Err(error) = tokio::task::spawn_blocking(self.cleanup()).await {
                crate::slog_warn!("consent approval cleanup task failed: {error}");
            }
        }
    }
}

impl Drop for ClaimedAsk {
    fn drop(&mut self) {
        if self.armed.load(Ordering::SeqCst) {
            let cleanup = self.cleanup();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let _ = runtime.spawn_blocking(cleanup);
            } else {
                cleanup();
            }
        }
    }
}

/// Run an authenticated Alfonso call, holding it on Cingulate whenever the access
/// check asks. `first` is the call's first response; `rerun` runs it again
/// with approved capabilities installed. Returns the final response with its
/// formatted text when the run produced one, or `None` when nobody waits.
pub async fn run_with_consent<F, Fut>(
    call: HeldCall,
    first: (Response, String),
    mut rerun: F,
) -> Option<(Response, Option<String>)>
where
    F: FnMut(AskRoute, Vec<String>) -> Fut,
    Fut: Future<Output = Option<(Response, String)>>,
{
    #[cfg(unix)]
    if let Some(plan) = password::Plan::from_response(&first.0) {
        drop(first);
        return password::run(&call, plan, None, &mut rerun).await;
    }
    let Some(grant) = requested_permission(&call, &first.0) else {
        return Some((first.0, Some(first.1)));
    };
    if !matches!(
        access_grants::ask_route(&call.identity),
        AskRoute::Consent { .. }
    ) {
        return Some((
            Response::error(
                &call.request_id,
                "path_outside_root",
                "outside-path access needs a permission-capable route",
            ),
            None,
        ));
    }
    if call.identity.run_owner.is_some() && run_permission_budget(&call).is_none() {
        return Some((
            unavailable_answer(&call, &grant, "no consent transport is connected"),
            None,
        ));
    }
    if access_grants::scope_grants_denial(&call.identity).is_some() {
        return Some((
            Response::error(
                &call.request_id,
                "path_outside_root",
                "outside-path access needs a permission-capable route",
            ),
            None,
        ));
    }
    let owner = SettlementOwner::new(&call);
    #[cfg(unix)]
    let mut ordinary = None;
    #[cfg(unix)]
    let result = run_held(
        &call,
        grant,
        &mut |route: AskRoute, permissions: Vec<String>| {
            // Only this callback, reached after the daemon hears the answer, can
            // furnish the ordinary permission for a later password-card dispatch.
            ordinary = Some((route.clone(), permissions.clone()));
            rerun(route, permissions)
        },
        &owner.0,
    )
    .await;
    #[cfg(not(unix))]
    let result = run_held(&call, grant, &mut rerun, &owner.0).await;
    owner.complete(&result);
    sandbox_escape::complete(&call, result.as_ref()).await;
    // A command whose shell permission was just approved can still need the
    // person's password approval. It has not started, so its call waits again.
    #[cfg(unix)]
    if let Some(plan) = result
        .as_ref()
        .and_then(|(first, _)| password::Plan::from_response(first))
    {
        drop(result);
        if persist_permission_hold(&call).await.is_err() {
            return password::unavailable(&call, &plan);
        }
        return password::run(&call, plan, ordinary, &mut rerun).await;
    }
    result
}

/// The route of a dispatch that carries the person's approval.
fn approved_route(call: &HeldCall, once: Vec<AccessGrant>) -> AskRoute {
    AskRoute::Consent {
        once,
        launch: super::access_grants::launch_key(&call.identity, "worker"),
    }
}

/// Wait for an approved run. `None` means nobody waits for its result: the run
/// answered elsewhere, or the consumer closed the route and the run was stopped.
async fn finish_approved_run(
    call: &HeldCall,
    route_hold: &RouteHold,
    running: impl Future<Output = Option<(Response, String)>>,
) -> Option<(Response, String)> {
    tokio::pin!(running);
    loop {
        tokio::select! {
            done = &mut running => return done,
            _ = tokio::time::sleep(SIGNAL_POLL) => {
                // The consumer closed the route while the approved run was in
                // flight: stop the run, which is the call's active job.
                if route_hold.closed() {
                    cancel_active_tool_call(
                        &call.active,
                        &call.executor,
                        call.route,
                        call.corr,
                        "route closed during an approved rerun",
                    );
                    return None;
                }
            }
        }
    }
}

async fn run_held<F, Fut>(
    call: &HeldCall,
    mut grant: Permission,
    mut rerun: F,
    flight: &Arc<SettlementFlight>,
) -> Option<(Response, Option<String>)>
where
    F: FnMut(AskRoute, Vec<String>) -> Fut,
    Fut: Future<Output = Option<(Response, String)>>,
{
    let route_hold = RouteHold::for_call(&call);
    if let Some(other) = flight.other_settled(false) {
        return other.result(call, &grant, &route_hold).await;
    }
    let deadline = (Instant::now()
        + sandbox_escape::hold_budget(&grant).unwrap_or_else(|| hold_budget(None)))
    .min(
        call.reply_deadline
            .checked_sub(RERUN_MARGIN)
            .unwrap_or_else(Instant::now),
    );
    let mut holder: Option<Arc<ClaimedAsk>> = None;
    let mut saved_folders = Vec::new();
    let mut asked_again = false;
    loop {
        let budget = run_permission_budget(call);
        let waiting = budget.map(|budget| budget.wait(call.route, call.corr));
        if budget.is_some_and(|budget| budget.remaining().is_zero()) {
            return Some((refused_answer(call, &grant, ACCESS_TIMEOUT, None), None));
        }
        let own = holder.as_ref().map(|claim| claim.holder.clone());
        let deadline = budget.map_or(deadline, |budget| Instant::now() + budget.remaining());
        let held = hold(call, grant, deadline, &route_hold, own, flight).await;
        drop(waiting);
        let held = match held {
            Hold::Lost { grant, .. } if !asked_again => {
                asked_again = true;
                Hold::Refile(grant)
            }
            held => held,
        };
        match held {
            Hold::Run {
                once,
                claim,
                approval_key,
                escape_run_once,
                saved_folder,
            } => {
                saved_folders.extend(saved_folder);
                if let Some(claim) = &claim {
                    claim.retry_after_deadline.store(false, Ordering::SeqCst);
                }
                holder = claim;
                let approved = once
                    .last()
                    .cloned()
                    .expect("an approval contains its requested capability");
                let shell: Vec<String> = once
                    .iter()
                    .flat_map(|permission| match permission {
                        Permission::Shell { permissions, .. }
                        | Permission::SandboxEscape { permissions, .. } => permissions.clone(),
                        Permission::File(_) => Vec::new(),
                    })
                    .collect();
                if let Err(error) = approved_command_started(call, &approval_key).await {
                    if let Some(claim) = holder.take() {
                        claim.clear().await;
                    }
                    return Some((unavailable_answer(call, &approved, &error), None));
                }
                #[cfg(any(unix, windows))]
                sandbox_escape::approve_worker_grant(call, &approved, escape_run_once);
                #[cfg(not(any(unix, windows)))]
                let _ = escape_run_once;
                let once = once
                    .into_iter()
                    .filter_map(|permission| match permission {
                        Permission::File(grant) => Some(grant),
                        Permission::Shell { .. } | Permission::SandboxEscape { .. } => None,
                    })
                    .collect();
                let running = rerun(approved_route(call, once), shell);
                let Some((response, mut text)) =
                    finish_approved_run(call, &route_hold, running).await
                else {
                    // Drop what was approved for a run that nobody waits for.
                    if let Some(claim) = holder.take() {
                        claim.clear().await;
                    }
                    return None;
                };
                match requested_permission(call, &response) {
                    Some(next) => {
                        if call.identity.run_owner.is_some()
                            && matches!(approved, Permission::Shell { .. })
                            && sandbox_escape::is_escape(&next)
                        {
                            // The ledger recorded the scanner-approved dispatch as
                            // started (DispatchStarted), but it asked for escape
                            // approval without launching a shell. Put the call back
                            // in Prepared so it can accept the next approval or
                            // be withdrawn if the run ends while waiting.
                            if let Err(error) = persist_permission_hold(call).await {
                                if let Some(claim) = holder.take() {
                                    claim.clear().await;
                                }
                                return Some((unavailable_answer(call, &next, &error), None));
                            }
                        }
                        // A new outside path has its own unanswered question.
                        flight.group.settled.store(false, Ordering::SeqCst);
                        grant = next;
                    }
                    None => {
                        if let Some(claim) = holder.take() {
                            // The approvals are used up by this run, whatever it returned.
                            claim.clear().await;
                        }
                        folder_choice::append_saved_folders(&mut text, &saved_folders);
                        return Some((response, Some(text)));
                    }
                }
            }
            Hold::Refile(next) => {
                match stop_signal(call, &route_hold) {
                    Some(Stop::Detach | Stop::Withdraw) => return None,
                    Some(Stop::RunEnded) => {
                        return Some((refused_answer(call, &next, "access_withdrawn", None), None));
                    }
                    None => {}
                }
                flight.group.settled.store(false, Ordering::SeqCst);
                grant = next;
            }
            Hold::Lost {
                grant,
                code,
                message,
            } => {
                let key = flight.key.clone();
                let _ = with_db(call, move |conn, _| asks::discard(conn, &key)).await;
                return Some((refused_answer(call, &grant, &code, Some(&message)), None));
            }
            Hold::Answer(response) => return Some((response, None)),
            Hold::Shared(result) => return Some(result),
            Hold::Abandoned => return None,
        }
    }
}

/// Whether a question for `permission` can name all its paths in the form
/// Approvals accepts. If it can't, nothing is asked.
fn consent_paths_representable(permission: &Permission) -> bool {
    let shell = match permission {
        Permission::SandboxEscape { shell, .. } => Some(shell.as_path()),
        Permission::File(_) | Permission::Shell { .. } => None,
    };
    std::iter::once(permission.path())
        .chain(shell)
        .all(|path| consent_path_text(path).is_some())
}

/// A path field of a consent request or of the record kept for it. The
/// callers check `consent_paths_representable` first; a path that got past
/// them is sent as it is, and Approvals refuses it.
pub(super) fn path_field(path: &Path) -> String {
    consent_path_text(path)
        .unwrap_or_else(|| path.to_string_lossy())
        .into_owned()
}

pub async fn with_db<T: Send + 'static>(
    call: &HeldCall,
    work: impl FnOnce(&rusqlite::Connection, &AppContext) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, String> {
    with_db_handle(call, move |db, ctx| {
        let conn = db.lock().map_err(|_| POISONED.to_string())?;
        work(&conn, ctx).map_err(|error| error.to_string())
    })
    .await
}

const POISONED: &str = "aft.db mutex is poisoned";

/// Run `work` on a blocking thread with the aft.db handle unlocked, for work
/// that takes the lock itself, possibly more than once.
pub async fn with_db_handle<T: Send + 'static>(
    call: &HeldCall,
    work: impl FnOnce(&crate::db::DbMutex, &AppContext) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return Err("executor actor is not registered".into());
    };
    tokio::task::spawn_blocking(move || {
        let db = ctx
            .db()
            .ok_or_else(|| "aft.db is unavailable".to_string())?;
        work(&db, &ctx)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// One ask ready to send.
#[derive(Clone)]
pub struct Prepared {
    pub key: AskKey,
    pub call_key: String,
    pub reused_file_card: bool,
    pub request: Value,
    pub selector: ScopeSelector,
    pub grant: Permission,
    head_request: Option<sandbox_escape::head_route::RequestOrigin>,
    /// The open card of an earlier try of this call that this ask replaces.
    replaces: Option<sandbox_escape::ReplacedCard>,
}

pub enum Prep {
    Ask(Prepared),
    /// Another dispatch of the same call is running with this call's approvals.
    Busy,
    /// The process that owned the offered escape token is gone.
    #[cfg(unix)]
    LostEscape,
}

pub fn selector(stamp: &subc_protocol::scope::ScopeStamp) -> ScopeSelector {
    ScopeSelector::new(
        stamp.owner.clone(),
        stamp.scope_ref.clone(),
        Some(stamp.scope_epoch),
    )
}

fn operation_name(operation: AccessOperation) -> &'static str {
    match operation {
        AccessOperation::Read => "read",
        AccessOperation::Write => "write",
    }
}

/// The ask's identity: tool, canonical arguments, resolved cwd, and the asking
/// scope at its epoch. A changed cwd or epoch is a different ask.
pub fn args_hash(identity: &RouteIdentity, tool: &str, arguments: &Value) -> String {
    let stamp = identity.scope.as_ref();
    cortexkit_role_tool_provider::catalog::composition_digest(&json!({
        "tool": tool,
        "arguments": arguments,
        "cwd": identity.project_root,
        "scope_ref": stamp.map(|stamp| stamp.scope_ref.clone()),
        "scope_epoch": stamp.map(|stamp| stamp.scope_epoch),
    }))
    .expect("ask identity is JSON")
}

/// Whether the worker's head holds `grant` itself, by its own policy or a
/// standing grant. A worker with no head never has an `allow` head policy.
fn head_policy(head: Option<&AccessPolicy>, grant: &AccessGrant) -> HeadPolicy {
    head.map_or(HeadPolicy::NotHeld, |policy| policy.head_policy(grant))
}

/// Resolve the worker's head policy, when `needed`, and run `check` with the
/// database unlocked. Commit only if the stored head policy is unchanged.
fn with_head_policy<T, R>(
    db: &crate::db::DbMutex,
    ctx: &AppContext,
    identity: &RouteIdentity,
    requested: Option<&AccessGrant>,
    check: impl Fn(Option<AccessPolicy>) -> R,
    commit: impl FnOnce(&rusqlite::Connection, R) -> rusqlite::Result<T>,
) -> Result<T, String> {
    let storage = ctx.storage_dir();
    let gate = ctx.grant_revoke_gate();
    let waited = std::cell::Cell::new(false);
    let timed_out = std::cell::Cell::new(false);
    access_grants::resolve_unlocked(
        db,
        |conn| {
            if let Some(requested) = requested {
                access_grants::consent_head_snapshot(
                    conn,
                    identity,
                    ctx,
                    timed_out.get() || gate.hold_person(),
                    requested,
                )
                .map_err(|error| error.to_string())
            } else {
                Ok(access_grants::HeadSnapshot::default())
            }
        },
        |head| {
            let policy = head.resolve(&storage);
            if head.person_could_cover()
                && requested
                    .is_some_and(|grant| head_policy(policy.as_ref(), grant) != HeadPolicy::Allow)
                && !waited.replace(true)
            {
                timed_out
                    .set(!gate.wait_for_drain(
                        crate::bounded_io::current().map(|budget| budget.deadline),
                    ));
                // resolve_unlocked re-reads after a drain and discards this result
                // if the stored authority changed. A timeout uses the ungated copy.
            }
            check(policy)
        },
        |conn, checked| commit(conn, checked).map_err(|error| error.to_string()),
        || POISONED.to_string(),
    )
}

pub(super) fn new_call_key() -> String {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("operating system random source for consent call keys");
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("aft-ask-{hex}")
}

/// Prepare an ask. A worker's ask carries its head's policy, which is resolved
/// on disk with the aft.db lock released; the ask's records are read and
/// written under the lock.
#[cfg(any(test, feature = "test-hooks"))]
// This crate's own tests call it on Unix only.
#[cfg_attr(windows, allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    db: &crate::db::DbMutex,
    ctx: &AppContext,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    grant: &AccessGrant,
    directory_scope: &AccessGrant,
    own_holder: Option<&str>,
    everyday: bool,
) -> Result<Prep, String> {
    prepare_file_card(
        db,
        ctx,
        identity,
        tool,
        arguments,
        grant,
        directory_scope,
        own_holder,
        everyday,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_file_card(
    db: &crate::db::DbMutex,
    ctx: &AppContext,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    grant: &AccessGrant,
    directory_scope: &AccessGrant,
    own_holder: Option<&str>,
    everyday: bool,
    choices: Option<folder_choice::Offer>,
) -> Result<Prep, String> {
    if let Some(reason) = access_grants::scope_grants_denial(identity) {
        return Err(format!("saved scope grants unavailable: {reason:?}"));
    }
    let worker = identity
        .scope
        .as_ref()
        .is_some_and(aft_base::scope_policy::is_coding_worker);
    with_head_policy(
        db,
        ctx,
        identity,
        worker.then_some(grant),
        |head| head,
        |conn, head| {
            prepare_locked(
                conn,
                head.as_ref(),
                identity,
                tool,
                arguments,
                grant,
                directory_scope,
                own_holder,
                everyday,
                choices,
            )
        },
    )
}

/// `head_access` is the worker's resolved head policy; it is only read for
/// asks from a `worker` scope.
#[allow(clippy::too_many_arguments)]
fn prepare_locked(
    conn: &rusqlite::Connection,
    head_access: Option<&AccessPolicy>,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    grant: &AccessGrant,
    directory_scope: &AccessGrant,
    own_holder: Option<&str>,
    everyday: bool,
    choices: Option<folder_choice::Offer>,
) -> rusqlite::Result<Prep> {
    let stamp = identity
        .scope
        .as_ref()
        .expect("only stamped Alfonso agents ask Cingulate");
    let key = AskKey {
        scope: access_grants::scope_key(identity),
        args_hash: args_hash(identity, tool, arguments),
    };
    let selector = selector(stamp);
    if let Some(record) = asks::get(conn, &key)? {
        if let (Some(call_key), Some(request), Some(pending)) = (
            record.call_key.clone(),
            record
                .request
                .clone()
                .filter(|request| everyday || !presence::is_everyday(request)),
            record.pending.clone(),
        ) {
            // Re-send the ask under the call key it was first sent with, so
            // Cingulate returns the same ask rather than a second one.
            expiry::touch(conn, &key, &call_key, expiry::wall_now())?;
            return Ok(Prep::Ask(Prepared {
                key,
                call_key,
                reused_file_card: true,
                request,
                selector,
                grant: pending,
                head_request: None,
                replaces: None,
            }));
        }
        if record.holder_is_live() && record.holder.as_deref() != own_holder {
            return Ok(Prep::Busy);
        }
        if record.call_key.is_none() && !record.holder_is_live() {
            // Approvals claimed by a process that has since ended are not
            // reused: the earlier call may or may not have run.
            asks::discard(conn, &key)?;
        }
    }
    let call_key = new_call_key();
    let mut scope_grant = directory_scope.clone();
    // `head_policy` says whether the worker's head itself holds the requested
    // access, which decides whether the head may allow it. Cingulate requires
    // it on asks from a `worker` scope and refuses it on every other kind.
    let head = match identity.scope.as_ref().map(|stamp| stamp.kind) {
        Some(subc_protocol::scope::ScopeKind::Worker) => {
            let file_head = head_policy(head_access, grant);
            // A head can approve a file without holding its containing tree.
            // Advertise that tree only when the head can delegate both choices.
            if file_head != HeadPolicy::Allow
                || (scope_grant != *grant
                    && head_policy(head_access, &scope_grant) != HeadPolicy::Allow)
            {
                scope_grant = grant.clone();
            }
            Some(file_head)
        }
        _ => None,
    };
    let mut request = request_params(
        &call_key,
        tool,
        operation_name(grant.operation),
        &path_field(&grant.path),
        &scope_reason(&scope_grant),
        &key.args_hash,
        &pattern(&scope_grant),
        head.map(head_policy_name),
    );
    presence::mark_everyday(&mut request, everyday);
    if let Some(choices) = choices {
        choices.store(&mut request);
    }
    asks::open(
        conn,
        &key,
        &call_key,
        &serde_json::to_value(&selector).expect("scope selector is JSON"),
        &request,
        grant,
        expiry::wall_now(),
    )?;
    Ok(Prep::Ask(Prepared {
        key,
        call_key,
        reused_file_card: false,
        request,
        selector,
        grant: Permission::File(grant.clone()),
        head_request: None,
        replaces: None,
    }))
}

#[allow(clippy::too_many_arguments)]
fn prepare_shell(
    conn: &rusqlite::Connection,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    permission: &Permission,
    own_holder: Option<&str>,
    everyday: bool,
) -> rusqlite::Result<Prep> {
    let stamp = identity
        .scope
        .as_ref()
        .expect("shell consent requires a scope stamp");
    let key = AskKey {
        scope: access_grants::scope_key(identity),
        args_hash: args_hash(identity, tool, arguments),
    };
    let selector = selector(stamp);
    if let Some(record) = asks::get(conn, &key)? {
        if let (Some(call_key), Some(request), Some(grant)) = (
            record.call_key.clone(),
            record
                .request
                .clone()
                .filter(|request| everyday || !presence::is_everyday(request)),
            record.pending.clone(),
        ) {
            return Ok(Prep::Ask(Prepared {
                key,
                call_key,
                reused_file_card: false,
                request,
                selector,
                grant,
                head_request: None,
                replaces: None,
            }));
        }
        if record.holder_is_live() && record.holder.as_deref() != own_holder {
            return Ok(Prep::Busy);
        }
        if record.call_key.is_none() && !record.holder_is_live() {
            asks::discard(conn, &key)?;
        }
    }
    let Permission::Shell { command, cwd, .. } = permission else {
        unreachable!("file permissions use prepare_locked");
    };
    let call_key = new_call_key();
    let mut request = request_params(
        &call_key,
        tool,
        "exec",
        &path_field(cwd),
        card_words::SHELL.literal(),
        &key.args_hash,
        command,
        None,
    );
    request["command"] = json!(command);
    presence::mark_everyday(&mut request, everyday);
    asks::open_permission(
        conn,
        &key,
        &call_key,
        &serde_json::to_value(&selector).expect("scope selector is JSON"),
        &request,
        permission,
        crate::db::call_ledger::now_ms(),
    )?;
    Ok(Prep::Ask(Prepared {
        key,
        call_key,
        reused_file_card: false,
        request,
        selector,
        grant: permission.clone(),
        head_request: None,
        replaces: None,
    }))
}

const READ_TREE_SCOPE_REASON: &str = card_words::READ_TREE.literal();
pub const READ_FILE_SCOPE_REASON: &str = card_words::READ_FILE.literal();
pub const WRITE_TREE_SCOPE_REASON: &str = card_words::WRITE_TREE.literal();
const WRITE_FILE_SCOPE_REASON: &str = card_words::WRITE_FILE.literal();

pub fn scope_reason(grant: &AccessGrant) -> String {
    match (grant.operation, grant.kind) {
        (AccessOperation::Read, GrantKind::Subtree) => READ_TREE_SCOPE_REASON.into(),
        (AccessOperation::Read, GrantKind::File) => READ_FILE_SCOPE_REASON.into(),
        (AccessOperation::Write, GrantKind::Subtree) => WRITE_TREE_SCOPE_REASON.into(),
        (AccessOperation::Write, GrantKind::File) => WRITE_FILE_SCOPE_REASON.into(),
    }
}

pub(crate) use crate::access_policy::directory_scope;
use crate::access_policy::directory_scope::{head_file_scope, worker_read_scope};

fn file_scope(grant: &AccessGrant, role: Option<ScopeKind>) -> AccessGrant {
    match role {
        Some(ScopeKind::Worker) => worker_read_scope(grant),
        Some(ScopeKind::Head) => head_file_scope(grant),
        _ => directory_scope(grant),
    }
}

fn file_scope_role(identity: &RouteIdentity) -> Option<ScopeKind> {
    if identity
        .scope
        .as_ref()
        .is_some_and(aft_base::scope_policy::is_coding_worker)
    {
        return Some(ScopeKind::Worker);
    }
    let _head = super::call_policy::head_scope_guard(identity, identity.trust);
    crate::access_policy::linked_worktree::head_session().map(|_| ScopeKind::Head)
}

pub async fn scope_before_db(grant: &AccessGrant, role: Option<ScopeKind>) -> AccessGrant {
    let probing = grant.clone();
    // A bounded helper still waits for its deadline. Keep that wait off the
    // async executor and outside the database mutex used for head-policy checks.
    tokio::task::spawn_blocking(move || file_scope(&probing, role))
        .await
        .unwrap_or_else(|_| grant.clone())
}

/// Settle the persisted card, not a fresh probe that can time out minutes after
/// the directory was offered. Older file-only cards must stay file-only.
pub fn advertised_scope(prep: &Prepared) -> Option<AccessGrant> {
    scope_for_pattern(prep, folder_choice::suggested_pattern(&prep.request)?, true)
}

fn scope_for_pattern(prep: &Prepared, advertised: &str, legacy_slash: bool) -> Option<AccessGrant> {
    let grant = prep.grant.file()?;
    if prep.request.get("kind").and_then(Value::as_str) != Some("tool_permission")
        || prep.request.get("operation").and_then(Value::as_str)
            != Some(operation_name(grant.operation))
    {
        return None;
    }
    if advertised == pattern(grant) {
        return Some(grant.clone());
    }
    if grant.kind != GrantKind::File {
        return None;
    }
    let parent = grant.path.parent()?;
    // Main agents' cards and worker read cards can name a repository ancestor.
    // Match the persisted pattern without probing: old cards keep their scope.
    // Only worker cards have head_policy, and their writes stay at the parent.
    let worker_write =
        grant.operation == AccessOperation::Write && prep.request.get("head_policy").is_some();
    for ancestor in parent.ancestors() {
        ancestor.parent()?;
        let directory = AccessGrant {
            path: ancestor.to_path_buf(),
            kind: GrantKind::Subtree,
            operation: grant.operation,
        };
        if advertised == pattern(&directory)
            || (legacy_slash && names_tree_with_a_slash(advertised, &directory))
        {
            return Some(directory);
        }
        if worker_write {
            break;
        }
    }
    None
}

/// The display pattern Cingulate shows for the capability an answer grants:
/// the path itself, or `<path>/**` for a whole directory tree (`<path>\**` on
/// Windows).
pub fn pattern(grant: &AccessGrant) -> String {
    let path = path_field(&grant.path);
    match grant.kind {
        GrantKind::File => path,
        GrantKind::Subtree => tree_pattern(&path),
    }
}

/// Whether a card saved on Windows before the pattern ended in `\**` offers
/// the folder `directory`. Such a card ends in `/**`, like on other systems.
fn names_tree_with_a_slash(pattern: &str, directory: &AccessGrant) -> bool {
    cfg!(windows)
        && pattern
            .strip_suffix("/**")
            .is_some_and(|folder| tree_pattern(folder) == self::pattern(directory))
}

/// The display pattern for everything below the folder `path`.
pub(super) fn tree_pattern(path: &str) -> String {
    let separator = std::path::MAIN_SEPARATOR;
    format!("{}{separator}**", path.trim_end_matches(separator))
}

pub enum ConsentEvent<'a> {
    Filed { tool: &'a str, epoch: u64 },
    Settled(&'a Settlement),
    Granted { epoch: u64 },
    CoveredByGrant,
}

pub fn log_consent(
    session: &str,
    harness: &str,
    event: ConsentEvent<'_>,
    ask: &str,
    grant: &Permission,
) {
    if !crate::logging::slog_info_enabled(module_path!()) {
        return;
    }
    let path_hash = cortexkit_role_tool_provider::catalog::composition_digest(&json!(grant.path()))
        .expect("canonical consent path is JSON");
    let kind = match grant {
        Permission::File(AccessGrant {
            kind: GrantKind::File,
            ..
        }) => "file",
        Permission::File(AccessGrant {
            kind: GrantKind::Subtree,
            ..
        }) => "subtree",
        Permission::Shell { .. } | Permission::SandboxEscape { .. } => "shell",
    };
    // Attribute only this emission; consent work may run on async or blocking
    // workers whose thread-local logging context belongs to an earlier call.
    crate::log_ctx::with_issuer(session.to_owned(), harness, || match event {
        ConsentEvent::Filed { tool, epoch } => {
            crate::slog_info!("consent ask filed ask={ask} tool={tool} kind={kind} scope_epoch={epoch} path_hash={path_hash:.12}");
        }
        ConsentEvent::Settled(settled) => {
            let outcome = match settled {
                Settlement::Allow { scope: true, .. } => "allow_scope",
                Settlement::Allow { scope: false, .. } => "allow_once",
                Settlement::Deny { .. } => "deny",
                // Withdrawal settles the card, not necessarily the call: a
                // saved folder grant can still authorize the waiting read.
                Settlement::Refused(code) if code == "access_withdrawn" => "access_withdrawn",
                Settlement::Refused(_) => "refused",
                Settlement::Pending => "pending",
            };
            crate::slog_info!(
                "consent answer settled ask={ask} outcome={outcome} path_hash={path_hash:.12}"
            );
        }
        ConsentEvent::Granted { epoch } => {
            crate::slog_info!("consent grant inserted ask={ask} kind={kind} scope_epoch={epoch} path_hash={path_hash:.12}");
        }
        ConsentEvent::CoveredByGrant => {
            crate::slog_info!(
                "consent call resumed ask={ask} outcome=covered_by_grant path_hash={path_hash:.12}"
            );
        }
    });
}

fn head_policy_name(policy: HeadPolicy) -> &'static str {
    match policy {
        HeadPolicy::Allow => "allow",
        HeadPolicy::NotHeld => "not_held",
    }
}

/// Base `consent.request` parameters: exactly the fields Cingulate accepts,
/// since it refuses unknown ones. Shell requests additionally supply `command`
/// and use the `exec` operation; they never create filesystem capabilities.
#[allow(clippy::too_many_arguments)]
pub fn request_params(
    call_key: &str,
    tool: &str,
    operation: &str,
    path: &str,
    reason: &str,
    args_hash: &str,
    pattern: &str,
    head_policy: Option<&str>,
) -> Value {
    let mut params = json!({
        "args_hash": args_hash,
        "call_key": call_key,
        "kind": "tool_permission",
        "operation": operation,
        "paths": [path],
        "pattern": pattern,
        "reason": reason,
        "tool": tool,
    });
    if let Some(policy) = head_policy {
        params["head_policy"] = json!(policy);
    }
    sorted_keys(&params)
}

/// Cingulate's answer as AFT applies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settlement {
    Pending,
    Allow { scope: bool, by_user: bool },
    Deny { note: Option<String> },
    Refused(String),
}

pub(super) fn malformed(what: &str) -> ConsentError {
    ConsentError::Unavailable(format!("cingulate's reply is not understood: {what}"))
}

/// The id in a `consent.request` result `{"elicitation_id": "acc_..."}`.
pub fn decode_elicitation_id(result: &Value) -> Result<String, ConsentError> {
    result
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("elicitation_id"))
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("acc_"))
        .map(str::to_string)
        .ok_or_else(|| malformed("consent.request did not return an acc_ elicitation_id"))
}

/// The state of the ask record `consent.await` and `consent.withdraw` return.
/// `pending:head` and `pending:user` are still open. `settled` carries the
/// answer and who gave it; an allow without `answered_by` counts as the
/// head's, so `finish` checks again that the head itself still holds the
/// access. `refused:<code>` (withdrawn, head gone) grants nothing, and the held
/// call ends with that `<code>` as its error code.
pub fn decode_record(record: &Value) -> Result<Settlement, ConsentError> {
    if record.get("kind").and_then(Value::as_str) == Some("sandbox_escape") {
        return sandbox_escape::decode_record(record);
    }
    if record.get("kind").and_then(Value::as_str) == Some("macos_permission") {
        return Err(ConsentError::Refused {
            code: "access_informational".into(),
            message: "macOS permission cards are informational and cannot be awaited".into(),
        });
    }
    let field = |name: &str| record.get(name).and_then(Value::as_str);
    let state = field("state").ok_or_else(|| malformed("the record has no state"))?;
    match state {
        "pending:head" | "pending:user" => Ok(Settlement::Pending),
        "settled" => {
            let by_user = match record.get("answered_by") {
                None | Some(Value::Null) => false,
                Some(Value::String(by)) if by == "head" => false,
                Some(Value::String(by)) if by == "user" => true,
                Some(_) => return Err(malformed("answered_by is neither head nor user")),
            };
            match field("outcome") {
                Some("allow_once") => Ok(Settlement::Allow {
                    scope: false,
                    by_user,
                }),
                Some("allow_scope") => Ok(Settlement::Allow {
                    scope: true,
                    by_user,
                }),
                Some("deny") => Ok(Settlement::Deny {
                    note: field("note").map(str::to_string),
                }),
                _ => Err(malformed("a settled record has no known outcome")),
            }
        }
        refused if refused.starts_with("refused:") => {
            let code = field("outcome")
                .filter(|outcome| outcome.starts_with("access_"))
                .unwrap_or(&refused["refused:".len()..]);
            Ok(Settlement::Refused(code.to_string()))
        }
        _ => Err(malformed("the record's state is unknown")),
    }
}

fn answer(call: &HeldCall, code: &str, message: String, prep_grant: &Permission) -> Response {
    Response::error_with_data(&call.request_id, code, message, json!({"ask": prep_grant}))
}

pub fn pending_answer(call: &HeldCall, grant: &Permission) -> Response {
    let recipient = if access_grants::alfonso_worker(&call.identity) {
        "your head"
    } else {
        "the user"
    };
    answer(
        call,
        "access_pending",
        format!(
            "Waiting for permission to {} {}. The request has gone to {}. End your turn now; you will be resumed with the answer, and then you should run this same call again.",
            grant.operation(),
            grant.path().display(),
            recipient
        ),
        grant,
    )
}

fn retry_answer(call: &HeldCall, grant: &Permission) -> Response {
    answer(call, "access_retry", ACCESS_RETRY_MESSAGE.to_owned(), grant)
}

fn unavailable_answer(call: &HeldCall, grant: &Permission, detail: &str) -> Response {
    if sandbox_escape::is_escape(grant) {
        return sandbox_escape::unavailable_answer(call);
    }
    answer(
        call,
        "access_unavailable",
        format!(
            "Outside access denied: the consent service is unavailable, so permission to {} {} could not be requested ({detail}).",
            grant.operation(),
            grant.path().display()
        ),
        grant,
    )
}

pub fn refused_answer(
    call: &HeldCall,
    grant: &Permission,
    code: &str,
    note: Option<&str>,
) -> Response {
    if sandbox_escape::is_escape(grant) {
        return sandbox_escape::refused_answer(call, code);
    }
    let target = format!("{} {}", grant.operation(), grant.path().display());
    let message = match code {
        "access_declined" => {
            declined_message(grant.operation(), &grant.path().display().to_string(), note)
        }
        "access_no_head" | "access_head_gone" => {
            format!("Nobody can be asked here for permission to {target}, so it stays closed. Go on without it, and say in your answer that you couldn't open it.")
        }
        "access_not_placed" => {
            format!("Outside access denied: the request for permission to {target} could not be placed.")
        }
        "access_withdrawn" => format!("The request for permission to {target} was withdrawn."),
        _ => match note {
            Some(detail) => format!("Outside access denied ({code}) for {target}: {detail}"),
            None => format!("Outside access denied ({code}) for {target}."),
        },
    };
    answer(call, code, message, grant)
}

pub(super) fn declined_message(
    operation: impl std::fmt::Display,
    path: &str,
    note: Option<&str>,
) -> String {
    let target = format!("{operation} {path}");
    match note {
        Some(note) => format!("Permission to {target} was declined: {note}"),
        None => format!("Permission to {target} was declined."),
    }
}

enum Stop {
    /// Nobody waits for the call any more and the ask goes with it.
    Withdraw,
    /// The transport dropped or the module is restarting: keep the ask so the
    /// retried call picks it up again.
    Detach,
    /// The codemode run's scope ended.
    RunEnded,
}

enum WaitStop {
    Signal(Stop),
    Budget,
}

fn wait_stop(call: &HeldCall, route_hold: &RouteHold, settled: bool) -> Option<WaitStop> {
    stop_signal(call, route_hold)
        .map(WaitStop::Signal)
        .or_else(|| {
            (!settled
                && run_permission_budget(call).is_some_and(|budget| budget.remaining().is_zero()))
            .then_some(WaitStop::Budget)
        })
}

async fn stop_wait(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    reason: WaitStop,
    retry: &AtomicBool,
    flight: &SettlementFlight,
) -> Hold {
    match reason {
        WaitStop::Signal(Stop::Detach) => Hold::Abandoned,
        WaitStop::Signal(Stop::Withdraw) => {
            if person_stop::waiting_elsewhere(flight) {
                return Hold::Abandoned;
            }
            // If an answer is claimed as the call stops, leave it available
            // for a retry, except for an escape whose token ends with the call.
            if !sandbox_escape::is_escape(&prep.grant) {
                retry.store(true, Ordering::SeqCst);
            }
            withdraw_card(
                call,
                prep,
                elicitation,
                flight.person_stopped.load(Ordering::Acquire),
            )
            .await;
            Hold::Abandoned
        }
        WaitStop::Signal(Stop::RunEnded) => {
            withdraw(call, prep, elicitation).await;
            Hold::Answer(refused_answer(call, &prep.grant, "access_withdrawn", None))
        }
        WaitStop::Budget => {
            retry.store(true, Ordering::SeqCst);
            withdraw(call, prep, elicitation).await;
            Hold::Answer(refused_answer(call, &prep.grant, ACCESS_TIMEOUT, None))
        }
    }
}

fn stop_signal(call: &HeldCall, route_hold: &RouteHold) -> Option<Stop> {
    let detached = || call.connection_cancel.is_cancelled() || call.drain.is_active();
    if detached() {
        return Some(Stop::Detach);
    }
    if route_hold.closed() {
        return Some(Stop::Withdraw);
    }
    if call
        .shell_claim
        .as_ref()
        .is_some_and(|claim| claim.cancel_requested())
    {
        return Some(Stop::Withdraw);
    }
    if call
        .identity
        .run_scope
        .get()
        .is_some_and(|scope| scope.revoked())
    {
        return Some(Stop::RunEnded);
    }
    if !matches!(call.tool.as_str(), "bash" | "powershell")
        && !active_tool_call_is_registered(&call.active, call.route, call.corr)
    {
        // Connection teardown cancels the connection before it drops calls,
        // so a call gone with the connection still up was cancelled or its
        // asker's route was reclaimed.
        return Some(if detached() {
            Stop::Detach
        } else {
            Stop::Withdraw
        });
    }
    None
}

fn consent_call(
    call: &HeldCall,
    prep: &Prepared,
    method: &'static str,
    params: Value,
    timeout: Duration,
) -> ConsentCall {
    ConsentCall {
        scope: prep.selector.clone(),
        project_root: call.identity.project_root.clone(),
        session: call.identity.session.clone(),
        method,
        params,
        timeout,
    }
}

/// Take the card back because its call ended. The person may have answered it
/// just before; that answer is kept for a repeat of the call, or saved.
async fn withdraw(call: &HeldCall, prep: &Prepared, elicitation: &str) {
    withdraw_card(call, prep, elicitation, false).await;
}

async fn withdraw_card(call: &HeldCall, prep: &Prepared, elicitation: &str, person_stopped: bool) {
    let offer = sandbox_escape::refuse_for_withdrawal(call, &prep.grant);
    let mut reply = Err(ConsentError::Unavailable(
        "no consent transport is connected".into(),
    ));
    if let Some(transport) = transport() {
        let params = person_stop::params(
            transport.as_ref(),
            elicitation,
            person_stopped,
            UNARY_TIMEOUT,
        )
        .await;
        reply = transport
            .call(consent_call(
                call,
                prep,
                "consent.withdraw",
                params,
                UNARY_TIMEOUT,
            ))
            .await;
        if let Err(error) = &reply {
            log::warn!("consent.withdraw failed for {elicitation}: {error:?}");
        }
        if call.identity.run_owner.is_some() {
            // An ended run can retrieve only an existing ask. Re-send its
            // original key to settle a racing answer, never to resume work.
            if let Ok(id) = presence::file(
                &*transport,
                consent_call(
                    call,
                    prep,
                    "consent.request",
                    folder_choice::wire_request(prep, transport.as_ref()).await,
                    UNARY_TIMEOUT,
                ),
            )
            .await
            {
                if let Ok(record) = transport
                    .call(consent_call(
                        call,
                        prep,
                        "consent.await",
                        json!({"elicitation_id": id, "timeout_ms": 0}),
                        UNARY_TIMEOUT,
                    ))
                    .await
                {
                    if let Ok(settled) = decode_record(&record) {
                        log_consent(
                            &call.identity.session,
                            &call.identity.harness,
                            ConsentEvent::Settled(&settled),
                            &id,
                            &prep.grant,
                        );
                    }
                }
            }
        }
    }
    if sandbox_escape::is_escape(&prep.grant) {
        if let Ok(record) = &reply {
            sandbox_escape::save_withdrawn(call, prep, elicitation, offer, record).await;
        }
        if person_stopped && reply.is_err() && call.ledger_key.is_some() {
            // The ledger marked this card before waking the live waiter. Keep
            // its row so the sweep can retry a withdrawal Approvals did not answer.
            return;
        }
        discard(call, prep).await;
    } else {
        answers::after_withdrawal(call, prep, elicitation, reply).await;
    }
}

async fn discard(call: &HeldCall, prep: &Prepared) {
    sandbox_escape::refuse_token(call, &prep.grant);
    // A retry can replace an open card for the same arguments. Settling the old
    // card must not delete its replacement.
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    let _ = with_db(call, move |conn, _| {
        expiry::discard_card(conn, &key, &call_key)
    })
    .await;
}

/// The transport that files the card for `grant`.
fn card_transport(grant: &Permission) -> Option<Arc<dyn ConsentTransport>> {
    if sandbox_escape::is_escape(grant) {
        sandbox_escape::card_transport()
    } else {
        transport()
    }
}

pub async fn hold(
    call: &HeldCall,
    grant: Permission,
    deadline: Instant,
    route_hold: &RouteHold,
    own_holder: Option<String>,
    flight: &Arc<SettlementFlight>,
) -> Hold {
    if !consent_paths_representable(&grant) {
        let mut response = refused_answer(call, &grant, "access_not_placed", None);
        response.data["reason"] = json!("consent_path_unrepresentable");
        return Hold::Answer(response);
    }
    let mut waiting = None;
    let _escape_waiter = if sandbox_escape::is_escape(&grant) {
        let waiting = expiry::watch(flight.key.clone()).await;
        if let Err(error) = expiry::attach_escape_retry(call, &flight.key).await {
            return Hold::Answer(unavailable_answer(call, &grant, &error));
        }
        Some(waiting)
    } else {
        None
    };
    if let Some(file) = grant.file() {
        waiting = Some(expiry::watch(flight.key.clone()).await);
        if let Some((approval_key, saved_folder)) = reconcile_covering_asks(call, file).await {
            return Hold::Run {
                once: vec![grant],
                claim: None,
                approval_key,
                escape_run_once: false,
                saved_folder,
            };
        }
    }
    let identity = call.identity.clone();
    let tool = call.tool.clone();
    let arguments = call.arguments.clone();
    let asked = grant.clone();
    let directory_scope = match grant.file() {
        Some(grant) => Some(folder_choice::offered_scope(call, grant).await),
        None => None,
    };
    let everyday = match card_transport(&grant) {
        Some(transport) => transport.owns_card_check_setting(UNARY_TIMEOUT).await,
        None => false,
    };
    #[cfg(unix)]
    let advertised_always = if sandbox_escape::is_escape(&asked) {
        if let Some(transport) = sandbox_escape::card_transport() {
            sandbox_escape::supports_optional_member(transport.sandbox_escape_always()).await
        } else {
            false
        }
    } else {
        false
    };
    #[cfg(not(unix))]
    let advertised_always = false;
    let (advertised_partly_read, advertised_command_note) = if sandbox_escape::is_escape(&asked) {
        if let Some(transport) = sandbox_escape::card_transport() {
            tokio::join!(
                sandbox_escape::supports_optional_member(transport.sandbox_escape_partly_read()),
                async {
                    advertised_always
                        && sandbox_escape::supports_optional_member(
                            transport.sandbox_escape_command_note(),
                        )
                        .await
                },
            )
        } else {
            (false, false)
        }
    } else {
        (false, false)
    };
    let prepared = with_db_handle(call, move |db, ctx| match &asked {
        Permission::File(grant) => {
            let (suggestion, choices) = directory_scope.expect("file scope was probed");
            prepare_file_card(
                db,
                ctx,
                &identity,
                &tool,
                &arguments,
                grant,
                &suggestion,
                own_holder.as_deref(),
                everyday,
                choices,
            )
        }
        Permission::SandboxEscape { .. } => sandbox_escape::prepare(
            db,
            &identity,
            &tool,
            &arguments,
            &asked,
            own_holder.as_deref(),
            everyday,
            Some((ctx, advertised_always)),
            advertised_partly_read,
            advertised_command_note,
        ),
        Permission::Shell { .. } => {
            let conn = db.lock().map_err(|error| error.to_string())?;
            prepare_shell(
                &conn,
                &identity,
                &tool,
                &arguments,
                &asked,
                own_holder.as_deref(),
                everyday,
            )
            .map_err(|error| error.to_string())
        }
    })
    .await;
    let mut prep = match prepared {
        Ok(Prep::Ask(prep)) => prep,
        #[cfg(unix)]
        Ok(Prep::LostEscape) => {
            return Hold::Answer(sandbox_escape::unavailable_answer(call));
        }
        Ok(Prep::Busy) => {
            return match flight.other_settled(false) {
                Some(other) => match other.result(call, &grant, route_hold).await {
                    Some(result) => Hold::Shared(result),
                    None => Hold::Abandoned,
                },
                // A claimed row has already received an answer. Its owner may
                // have been cancelled while asynchronous cleanup is still running.
                None => Hold::Answer(retry_answer(call, &grant)),
            };
        }
        Err(error) => return Hold::Answer(unavailable_answer(call, &grant, &error)),
    };
    if let Some(waiting) = waiting.as_mut() {
        waiting.remember(call, &prep);
    }
    if sandbox_escape::is_escape(&prep.grant) {
        if let Err(error) = expiry::link_escape_card(call, &prep.key).await {
            return Hold::Answer(unavailable_answer(call, &prep.grant, &error));
        }
    }
    if let Some(replaced) = &prep.replaces {
        sandbox_escape::withdraw_replaced(call, &prep, replaced).await;
    }
    sandbox_escape::track(call, &prep);
    // A worker's escape may go to its head before the person's card.
    if let Some(answered) =
        sandbox_escape::head_route::ask(call, &mut prep, deadline, route_hold).await
    {
        return answered;
    }
    let Some(transport) = card_transport(&prep.grant) else {
        if presence::required(&prep.request) {
            return Hold::Answer(answer(
                call,
                "access_unavailable",
                presence::FILING_REFUSAL.into(),
                &prep.grant,
            ));
        }
        return Hold::Answer(unavailable_answer(
            call,
            &prep.grant,
            "no consent transport is connected",
        ));
    };
    // Register before sending: a sibling's folder answer can arrive while
    // Cingulate is still returning this request's elicitation id.
    let live = track_live_coverable(call, &prep);
    let file_request = folder_choice::wire_request(&prep, transport.as_ref()).await;
    let reply = presence::file(
        &*transport,
        consent_call(call, &prep, "consent.request", file_request, UNARY_TIMEOUT),
    )
    .await;
    let elicitation = match reply {
        Ok(elicitation) => elicitation,
        // Preparing the ask again drops the mark and takes a new call key.
        Err(ConsentError::Refused { code, .. }) if code == presence::EVERYDAY_NOT_TAKEN => {
            return Hold::Refile(prep.grant.clone());
        }
        Err(error) if presence::required(&prep.request) => {
            // Keep the body on an uncertain filing so a retry uses the same key.
            if matches!(error, ConsentError::Refused { code, .. } if code != "access_unavailable") {
                discard(call, &prep).await;
            }
            return Hold::Answer(answer(
                call,
                "access_unavailable",
                presence::FILING_REFUSAL.into(),
                &prep.grant,
            ));
        }
        Err(error) => return failed(call, &prep, error).await,
    };
    log_consent(
        &call.identity.session,
        &call.identity.harness,
        ConsentEvent::Filed {
            tool: &call.tool,
            epoch: prep.key.scope.epoch,
        },
        &elicitation,
        &prep.grant,
    );
    {
        let key = prep.key.clone();
        let call_key = prep.call_key.clone();
        let id = elicitation.clone();
        let _ = with_db(call, move |conn, _| {
            asks::set_elicitation(conn, &key, &call_key, &id)
        })
        .await;
    }
    if let Some((covered, covering)) = live.record_elicitation(&elicitation) {
        withdraw_covered_ask(&covered, &covering).await;
    }
    sandbox_escape::note_filed(call, &prep, &elicitation).await;
    sandbox_escape::watch_offer(call, &prep, &elicitation, Arc::clone(&transport));
    // Await at least once, even with no budget left, so an ask that already
    // settled (a retry after the answer) is applied rather than parked.
    let mut first = true;
    let mut backoff = ConsentBackoff::default();
    loop {
        let now = Instant::now();
        if run_permission_budget(call).is_some_and(|budget| budget.remaining().is_zero()) {
            withdraw(call, &prep, &elicitation).await;
            return Hold::Answer(refused_answer(call, &prep.grant, ACCESS_TIMEOUT, None));
        }
        if now >= deadline && !first {
            break;
        }
        first = false;
        let wait = deadline.saturating_duration_since(now).min(MAX_AWAIT);
        let applied = Arc::new(StdMutex::new(None));
        let settled_received = Arc::new(AtomicBool::new(false));
        let receipt_settled = Arc::clone(&settled_received);
        let receipt_flight = Arc::clone(flight);
        let retry_after_deadline = Arc::new(AtomicBool::new(false));
        let receipt_retry = Arc::clone(&retry_after_deadline);
        let received = Arc::clone(&applied);
        let receipt_call = call.clone();
        let receipt_prep = prep.clone();
        let ask_id = elicitation.clone();
        let awaited = transport.call_with_receipt(
            consent_call(
                call,
                &prep,
                "consent.await",
                json!({"elicitation_id": elicitation, "timeout_ms": wait.as_millis() as u64}),
                wait + UNARY_TIMEOUT,
            ),
            Box::new(move |record| {
                Box::pin(async move {
                    if let Ok(decoded) =
                        sandbox_escape::decode_for_prep(&receipt_prep, &record, &ask_id)
                    {
                        if decoded.0 != Settlement::Pending {
                            receipt_settled.store(true, Ordering::SeqCst);
                            let other = (!matches!(decoded.0, Settlement::Allow { .. })
                                || presence::accepts(&receipt_prep.request, &record))
                            .then(|| receipt_flight.other_settled(true))
                            .flatten();
                            if let Some(other) = other {
                                let route_hold = RouteHold::for_call(&receipt_call);
                                let result = other
                                    .result(&receipt_call, &receipt_prep.grant, &route_hold)
                                    .await;
                                *received.lock().unwrap() = Some(match result {
                                    Some(result) => Hold::Shared(result),
                                    None => Hold::Abandoned,
                                });
                                return Ok(record);
                            }
                            log_consent(
                                &receipt_call.identity.session,
                                &receipt_call.identity.harness,
                                ConsentEvent::Settled(&decoded.0),
                                &ask_id,
                                &receipt_prep.grant,
                            );
                            let result = finish(
                                &receipt_call,
                                &receipt_prep,
                                decoded,
                                &record,
                                receipt_retry,
                                &ask_id,
                            )
                            .await;
                            *received
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                        }
                    }
                    Ok(record)
                })
            }),
        );
        tokio::pin!(awaited);
        let mut local_deadline = None;
        let reply = loop {
            tokio::select! {
                reply = &mut awaited => break Some(reply),
                _ = tokio::time::sleep(SIGNAL_POLL) => {
                    if let Some(reason) = wait_stop(call, route_hold, settled_received.load(Ordering::SeqCst)) {
                        return stop_wait(call, &prep, &elicitation, reason, &retry_after_deadline, flight).await;
                    }
                    if Instant::now() >= deadline {
                        let received_settlement = settled_received.load(Ordering::SeqCst);
                        #[cfg(any(test, feature = "test-hooks"))]
                        let received_settlement = received_settlement && test_hooks::SETTLED_DEADLINE_ENABLED.load(Ordering::SeqCst);
                        if received_settlement {
                            if let Some(result) = applied.lock().unwrap().take() {
                                return result;
                            }
                            let bound = local_deadline.get_or_insert_with(|| (Instant::now() + settled_wait_budget()).min(call.reply_deadline));
                            #[cfg(any(test, feature = "test-hooks"))]
                            test_hooks::settled_deadline_waiting();
                            if Instant::now() < *bound {
                                continue;
                            }
                            retry_after_deadline.store(true, Ordering::SeqCst);
                            crate::log_ctx::with_issuer(call.identity.session.clone(), &call.identity.harness, || {
                                crate::slog_warn!("consent settled application exceeded local wait bound ask={elicitation}");
                            });
                            return Hold::Answer(retry_answer(call, &prep.grant));
                        }
                        // Mark expiry first: a background task may still claim
                        // the answer after we tell the caller it can retry.
                        retry_after_deadline.store(true, Ordering::SeqCst);
                        break None;
                    }
                }
            }
        };
        if let Some(result) = applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            return result;
        }
        if matches!(&reply, Some(Err(error)) if error.interrupted()) {
            // The route stopped, not the card. Only the original id can
            // report an answer or the card's expiry after Cingulate returns.
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.into()) => {
                    if let Some(reason) = wait_stop(call, route_hold, false) {
                        return stop_wait(call, &prep, &elicitation, reason, &retry_after_deadline, flight).await;
                    }
                    break;
                }
                stop = backoff.pause(|| wait_stop(call, route_hold, false)) => {
                    if let Some(reason) = stop {
                        return stop_wait(call, &prep, &elicitation, reason, &retry_after_deadline, flight).await;
                    }
                }
            }
            continue;
        }
        backoff = ConsentBackoff::default();
        match reply.map(|reply| {
            reply.and_then(|record| {
                sandbox_escape::decode_for_prep(&prep, &record, &elicitation)
                    .map(|decoded| (decoded, record))
            })
        }) {
            None | Some(Ok(((Settlement::Pending, _), _))) => {}
            Some(Ok((decoded, record))) => {
                return finish(
                    call,
                    &prep,
                    decoded,
                    &record,
                    retry_after_deadline,
                    &elicitation,
                )
                .await
            }
            Some(Err(ConsentError::Refused { code, message }))
                if card_unknown(&code) && !sandbox_escape::is_escape(&prep.grant) =>
            {
                log::info!("Cingulate doesn't know consent card {elicitation} any more: {code}");
                return Hold::Lost {
                    grant: prep.grant.clone(),
                    code,
                    message,
                };
            }
            Some(Err(error)) => return failed(call, &prep, error).await,
        }
    }
    if sandbox_escape::is_escape(&prep.grant) {
        withdraw(call, &prep, &elicitation).await;
        return Hold::Answer(sandbox_escape::expired_answer(call));
    }
    park(call, &prep, &elicitation);
    if let Some(waiting) = waiting {
        waiting.finish().await;
    }
    Hold::Answer(pending_answer(call, &prep.grant))
}

/// Whether Cingulate's refusal means that it has no such card of AFT's. That
/// happens when it starts with an empty database, or with one that was restored
/// from before the card was filed.
fn card_unknown(code: &str) -> bool {
    matches!(code, "elicitation_not_found" | "elicitation_not_owner")
}

/// A transport failure, and Cingulate's own `access_unavailable`, keep the
/// persisted ask so the retried call re-sends its call key. Any other refusal
/// code Cingulate sends (for example `access_no_head`, `access_not_alfonso`,
/// `elicitation_invalid_request`) discards the ask, and
/// the held call ends with that same code.
async fn failed(call: &HeldCall, prep: &Prepared, error: ConsentError) -> Hold {
    match error {
        ConsentError::Unavailable(detail) | ConsentError::ScopeGone(detail) => {
            Hold::Answer(unavailable_answer(call, &prep.grant, &detail))
        }
        ConsentError::Refused { code, message } if code == "access_unavailable" => {
            Hold::Answer(unavailable_answer(call, &prep.grant, &message))
        }
        ConsentError::Refused { code, message } => {
            discard(call, prep).await;
            Hold::Answer(refused_answer(call, &prep.grant, &code, Some(&message)))
        }
    }
}

pub enum Applied {
    Run(Vec<Permission>),
    /// The head no longer holds what it allowed.
    HeadNotHeld,
    /// Another dispatch claimed the answer first, or the ask is gone.
    NotClaimed,
    Withdrawn,
}

async fn finish(
    call: &HeldCall,
    prep: &Prepared,
    (settled, save_worktrees): (Settlement, Option<bool>),
    record: &Value,
    retry_after_deadline: Arc<AtomicBool>,
    elicitation: &str,
) -> Hold {
    if matches!(settled, Settlement::Allow { .. }) && !presence::accepts(&prep.request, record) {
        sandbox_escape::note_settlement(
            call,
            prep,
            &Settlement::Refused(presence::ANSWER_CODE.into()),
            elicitation,
        )
        .await;
        discard(call, prep).await;
        return presence_answer(call, &prep.grant);
    }
    let settled =
        sandbox_escape::save_observed(call, prep, elicitation, settled, save_worktrees).await;
    sandbox_escape::note_settlement(call, prep, &settled, elicitation).await;
    if call.identity.run_owner.is_some() {
        if call
            .identity
            .run_scope
            .get()
            .is_some_and(|scope| scope.revoked())
        {
            withdraw(call, prep, elicitation).await;
            return Hold::Answer(refused_answer(call, &prep.grant, "access_withdrawn", None));
        }
        if run_permission_budget(call).is_some_and(|budget| budget.remaining().is_zero()) {
            withdraw(call, prep, elicitation).await;
            return Hold::Answer(refused_answer(call, &prep.grant, ACCESS_TIMEOUT, None));
        }
        if let Some(budget) = run_permission_budget(call) {
            budget.stop(call.route, call.corr);
        }
    }
    #[cfg(any(test, feature = "test-hooks"))]
    if matches!(settled, Settlement::Deny { .. } | Settlement::Refused(_)) {
        let request = call.request_id.clone();
        tokio::task::spawn_blocking(move || test_hooks::wait_at_finish(&request, false))
            .await
            .expect("refusal application gate completes");
    }
    match settled {
        Settlement::Pending => unreachable!("finish runs on settled answers"),
        Settlement::Deny { note } => {
            discard(call, prep).await;
            if let Some(key) = &call.ledger_key {
                super::rich_ui::display::consent_denied(key);
            }
            Hold::Answer(refused_answer(
                call,
                &prep.grant,
                "access_declined",
                note.as_deref(),
            ))
        }
        Settlement::Refused(code) => {
            // A covering folder grant can have withdrawn the card while the
            // call waited. Apply the covering grant before considering refile.
            if code == "access_withdrawn" {
                if let Some(run) =
                    try_apply_covering_grant(call, prep, retry_after_deadline, elicitation).await
                {
                    return run;
                }
                if prep.reused_file_card {
                    return expiry::refile_withdrawn(call, prep).await;
                }
            }
            discard(call, prep).await;
            if code == aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE {
                sandbox_escape::warn_declined_approval(prep, record, elicitation);
            }
            Hold::Answer(refused_answer(call, &prep.grant, &code, None))
        }
        Settlement::Allow { scope, by_user } => {
            let selected = if scope {
                match folder_choice::scope_to_save(prep, record, Some(call)).await {
                    Ok(selected) => selected,
                    Err(reason) => {
                        discard(call, prep).await;
                        return Hold::Answer(refused_answer(
                            call,
                            &prep.grant,
                            "access_declined",
                            Some(reason),
                        ));
                    }
                }
            } else {
                None
            };
            let holder = asks::new_holder();
            let identity = call.identity.clone();
            let key = prep.key.clone();
            let call_key = prep.call_key.clone();
            let ledger_key = call
                .identity
                .run_owner
                .as_ref()
                .and(call.ledger_key.clone());
            let scope = selected.is_some();
            let saved_folder = selected
                .as_ref()
                .filter(|selected| selected.chosen_folder)
                .map(|selected| selected.grant.path.clone());
            let grant = selected.map_or_else(
                || prep.grant.clone(),
                |selected| Permission::File(selected.grant),
            );
            let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
                return Hold::Answer(unavailable_answer(
                    call,
                    &prep.grant,
                    "executor actor is not registered",
                ));
            };
            let Some(db) = ctx.db() else {
                return Hold::Answer(unavailable_answer(
                    call,
                    &prep.grant,
                    "aft.db is unavailable",
                ));
            };
            // Application and cleanup must use the same pinned database even
            // if the actor's context or database slot is replaced meanwhile.
            let claim = Arc::new(ClaimedAsk {
                db: Arc::clone(&db),
                key: key.clone(),
                holder: holder.clone(),
                armed: AtomicBool::new(true),
                retry_after_deadline,
                // Claim clears the persisted request fields. Keep the original
                // card rather than rereading a row another dispatch may own.
                original: (!scope).then(|| prep.clone()),
                elicitation: elicitation.to_owned(),
            });
            let ownership = Arc::clone(&claim);
            let claimant = holder.clone();
            #[cfg(any(test, feature = "test-hooks"))]
            let request_id = call.request_id.clone();
            let (applied, sweep) = tokio::task::spawn_blocking(move || {
                // Blocking work survives cancellation of the waiting future.
                // The captured owner keeps the claim alive through the commit.
                #[cfg(any(test, feature = "test-hooks"))]
                test_hooks::wait_at_finish(&request_id, false);
                let applied = apply_allow(
                    &db,
                    &ctx,
                    &identity,
                    &key,
                    &call_key,
                    &claimant,
                    &grant,
                    ledger_key.as_ref(),
                    scope,
                    by_user,
                );
                #[cfg(any(test, feature = "test-hooks"))]
                test_hooks::wait_at_finish(&request_id, true);
                let sweep = grant
                    .file()
                    .filter(|_| scope && matches!(&applied, Ok(Applied::Run(_))))
                    .and_then(|grant| {
                        start_covered_ask_sweep(&identity, grant, &key, &ownership.elicitation)
                    });
                (applied, sweep)
            })
            .await
            .unwrap_or_else(|error| (Err(error.to_string()), None));
            if let Some(sweep) = sweep {
                let _ = sweep.await;
            }
            match applied {
                Ok(Applied::Run(once)) => Hold::Run {
                    once,
                    claim: Some(claim),
                    approval_key: prep.call_key.clone(),
                    saved_folder,
                    escape_run_once: sandbox_escape::answered_run_once(
                        &prep.grant,
                        record,
                        by_user,
                    ),
                },
                Ok(Applied::HeadNotHeld) => Hold::Answer(refused_answer(
                    call,
                    &prep.grant,
                    "access_declined",
                    Some("the head no longer holds this permission itself"),
                )),
                Ok(Applied::NotClaimed) => Hold::Answer(retry_answer(call, &prep.grant)),
                Ok(Applied::Withdrawn) => {
                    Hold::Answer(refused_answer(call, &prep.grant, "access_withdrawn", None))
                }
                Err(error) => Hold::Answer(unavailable_answer(call, &prep.grant, &error)),
            }
        }
    }
}

/// Whether an answer for `grant` may become a standing AFT grant. A shell
/// approval never does. A file permission through `/proc/self` or its kin does
/// not either: it names another folder in every process, so its answer covers
/// the asking call only.
async fn may_be_saved(grant: &Permission) -> bool {
    let Some(file) = grant.file() else {
        return false;
    };
    let path = file.path.clone();
    // Following links can wait on a slow disk.
    tokio::task::spawn_blocking(move || !aft_base::path_resolution::differs_per_process(&path))
        .await
        .unwrap_or(false)
}

fn presence_answer(call: &HeldCall, grant: &Permission) -> Hold {
    Hold::Answer(answer(
        call,
        presence::ANSWER_CODE,
        presence::ANSWER_REFUSAL.into(),
        grant,
    ))
}

/// Record an allow answer: claim the ask's approvals and, for a scope answer,
/// store the grant. A head's answer is first checked against the head's
/// current policy, resolved on disk with the aft.db lock released. The grant
/// to save has already been checked against the advertised path.
#[allow(clippy::too_many_arguments)]
pub fn apply_allow(
    db: &crate::db::DbMutex,
    ctx: &AppContext,
    identity: &RouteIdentity,
    key: &AskKey,
    call_key: &str,
    claimant: &str,
    grant: &Permission,
    ledger_key: Option<&crate::db::call_ledger::Key>,
    scope: bool,
    by_user: bool,
) -> Result<Applied, String> {
    if scope {
        if let Some(reason) = access_grants::scope_grants_denial(identity) {
            return Err(format!("saved scope grants unavailable: {reason:?}"));
        }
    }
    struct CheckedAllow {
        head_holds: bool,
        head_default_allows: bool,
        saved: Option<AccessGrant>,
    }
    let check = |head: Option<AccessPolicy>| {
        let file = grant.file();
        let head_holds = by_user
            || file.is_some_and(|file| head_policy(head.as_ref(), file) == HeadPolicy::Allow);
        let head_default_allows = !by_user
            && scope
            && head_holds
            && file.is_some_and(|file| access_grants::head_default_allows(head.as_ref(), file));
        // Resolving again after the comparison with the card could follow a
        // newly swapped link. Insert only the grant the caller checked.
        let saved = file.filter(|_| scope && head_holds).cloned();
        CheckedAllow {
            head_holds,
            head_default_allows,
            saved,
        }
    };
    let mut granted_card = None;
    let mut journal = None;
    let requested = if by_user { None } else { grant.file() };
    let result = with_head_policy(db, ctx, identity, requested, check, |conn, checked| {
        let mut apply = || -> rusqlite::Result<Applied> {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let applied = (|| -> rusqlite::Result<Applied> {
                let conn = &*tx;
                let audit = if scope { asks::get(conn, key)? } else { None };
                // The head may remain live after its program ended. Fence the
                // asking scope, not only the head that would receive the grant.
                if approval_origin_ended(conn, identity, &key.scope)? {
                    expiry::discard_card(conn, key, call_key)?;
                    return Ok(Applied::Withdrawn);
                }
                if let Some(ledger_key) = ledger_key {
                    if !crate::db::call_ledger::get(conn, ledger_key)?
                        .is_some_and(|row| row.state == crate::db::call_ledger::State::Prepared)
                    {
                        expiry::discard_card(conn, key, call_key)?;
                        return Ok(Applied::Withdrawn);
                    }
                }
                // A head may pass on only what it holds now: its authority is
                // checked again against the head's current policy and grants.
                if !checked.head_holds {
                    expiry::discard_card(conn, key, call_key)?;
                    return Ok(Applied::HeadNotHeld);
                }
                if scope && checked.saved.is_none() {
                    expiry::discard_card(conn, key, call_key)?;
                    return Ok(Applied::Withdrawn);
                }
                let Some(claimed) = asks::claim_in_transaction(conn, key, call_key, claimant)?
                else {
                    return Ok(Applied::NotClaimed);
                };
                if scope {
                    // The card whose answer saved this grant, so the
                    // permissions page can name it.
                    let card_ref = audit
                        .as_ref()
                        .and_then(|record| record.elicitation_id.as_deref());
                    let source = access_grants::answer_source(
                        conn,
                        identity,
                        by_user,
                        checked.head_default_allows,
                        grant.file().expect("only file scopes persist"),
                    )?;
                    crate::db::access_grants::insert_resolved_with_source(
                        conn,
                        &access_grants::policy_scope_key(identity),
                        checked.saved.as_ref().expect("only file scopes persist"),
                        card_ref,
                        source,
                    )?;
                    granted_card = audit.map(|record| record.elicitation_id);
                }
                journal = claimed.journal;
                Ok(Applied::Run(claimed.approved))
            })()?;
            tx.commit()?;
            Ok(applied)
        };
        let Some(stamp) = identity.scope.as_ref() else {
            return Ok(Applied::Withdrawn);
        };
        let live_apply = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(apply),
            None => Some(apply()),
        };
        ctx.bash_background()
            .with_live_scope(stamp, live_apply)
            .flatten()
            .unwrap_or_else(|| {
                expiry::discard_card(conn, key, call_key)?;
                Ok(Applied::Withdrawn)
            })
    });
    if result.is_ok() {
        crate::db::store_journal::append(journal);
    }
    if let (Ok(Applied::Run(_)), Some(card)) = (&result, granted_card) {
        log_consent(
            &identity.session,
            &identity.harness,
            ConsentEvent::Granted {
                epoch: key.scope.epoch,
            },
            card.as_deref().unwrap_or(call_key),
            grant,
        );
    }
    result
}

fn approval_origin_ended(
    conn: &rusqlite::Connection,
    identity: &RouteIdentity,
    scope: &crate::db::access_grants::ScopeKey,
) -> rusqlite::Result<bool> {
    Ok(identity.run_scope.get().is_some_and(|run| run.revoked())
        || crate::db::access_grants::scope_ended(conn, scope)?)
}

/// A run-scoped call that ends with `access_pending` leaves its ask with the
/// run, so the ask is withdrawn when the run's scope ends.
fn park(call: &HeldCall, prep: &Prepared, elicitation: &str) {
    let Some(scope) = call.identity.run_scope.get() else {
        return;
    };
    let Some(db) = call
        .executor
        .actor_context(&call.identity.root)
        .and_then(|ctx| ctx.db())
    else {
        return;
    };
    scope.park_ask(ParkedAsk {
        call: consent_call(
            call,
            prep,
            "consent.withdraw",
            json!({"elicitation_id": elicitation}),
            UNARY_TIMEOUT,
        ),
        key: prep.key.clone(),
        file_call_key: prep.grant.file().map(|_| prep.call_key.clone()),
        db,
    });
}

/// An ask left open by a run-scoped call.
pub struct ParkedAsk {
    pub call: ConsentCall,
    pub key: AskKey,
    pub file_call_key: Option<String>,
    pub db: Arc<crate::db::DbMutex>,
}

/// Withdraw the asks a codemode run left open, once its scope has ended. An
/// answer in the reply is of no use then: no call can be repeated in the run,
/// and an ended scope can't get a permission.
pub(super) async fn withdraw_parked(parked: Vec<ParkedAsk>) {
    for ask in parked {
        let _waiting = if let Some(call_key) = ask.file_call_key.as_ref() {
            let Some(waiting) = expiry::watch_parked(&ask.db, &ask.key, call_key).await else {
                continue;
            };
            Some(waiting)
        } else {
            None
        };
        if let Some(transport) = transport() {
            if let Err(error) = transport.call(ask.call.clone()).await {
                log::warn!("consent.withdraw for an ended run failed: {error:?}");
            }
        }
        let db = Arc::clone(&ask.db);
        let key = ask.key.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(conn) = db.lock() {
                if let Some(call_key) = ask.file_call_key {
                    let _ = expiry::discard_card(&conn, &key, &call_key);
                } else {
                    let _ = asks::discard(&conn, &key);
                }
            }
        })
        .await;
    }
}

pub static REATTACHED: LazyLock<StdMutex<HashSet<(String, String, u64)>>> =
    LazyLock::new(|| StdMutex::new(HashSet::new()));

pub fn open_prepared(record: asks::AskRecord) -> Option<(Prepared, Option<String>)> {
    let request = record.request?;
    // Reattaching a scope does not restore the tool call that can receive the
    // head's reply. Leave the ask for that call's retry instead of filing a card.
    if sandbox_escape::head_route::owns(&request) {
        return None;
    }
    #[cfg(unix)]
    if sandbox_escape::recovery_is_live_only(&request) {
        return None;
    }
    Some((
        Prepared {
            key: record.key,
            call_key: record.call_key?,
            reused_file_card: false,
            request,
            selector: serde_json::from_value(record.selector).ok()?,
            grant: record.pending?,
            head_request: None,
            replaces: None,
        },
        record.elicitation_id,
    ))
}

/// Poll a persisted ask without waiting for another user answer. Only a saved
/// scope approval can be applied without running the original call; once and
/// refusal answers remain on that call's key for its own retry to handle.
async fn reconcile_scope_answer(
    ctx: &Arc<AppContext>,
    identity: &RouteIdentity,
    prep: Prepared,
    mut elicitation: Option<String>,
    resend: bool,
    pending: Option<&AccessGrant>,
) -> Option<(String, Option<PathBuf>)> {
    if prep.key.scope != access_grants::scope_key(identity) {
        return None;
    }
    let db = ctx.db()?;
    let _recovery = if prep.grant.file().is_some() {
        Some(expiry::watch_reconciliation(&db, &prep).await?)
    } else {
        None
    };
    let transport = transport()?;
    let method_call = |method, params| ConsentCall {
        scope: prep.selector.clone(),
        project_root: identity.project_root.clone(),
        session: identity.session.clone(),
        method,
        params,
        timeout: UNARY_TIMEOUT,
    };
    if resend || elicitation.is_none() {
        let request = folder_choice::wire_request(&prep, transport.as_ref()).await;
        let id = presence::file(&*transport, method_call("consent.request", request))
            .await
            .ok()?;
        let key = prep.key.clone();
        let call_key = prep.call_key.clone();
        let saved_id = id.clone();
        let db = Arc::clone(&db);
        tokio::task::spawn_blocking(move || {
            let conn = db.lock().ok()?;
            asks::set_elicitation(&conn, &key, &call_key, &saved_id).ok()
        })
        .await
        .ok()??;
        elicitation = Some(id);
    }
    let elicitation = elicitation?;
    let reply = transport
        .call(method_call(
            "consent.await",
            json!({"elicitation_id": elicitation, "timeout_ms": 0}),
        ))
        .await
        .ok()?;
    let settled = decode_record(&reply).ok()?;
    let lasting = lasting_allow(&prep, &settled, &reply).await?;
    if let Some(pending) = pending {
        if !lasting
            .grant
            .covers_kind(pending.operation, &pending.path, pending.kind)
        {
            return None;
        }
    }
    let chosen = lasting.chosen_folder.then(|| lasting.grant.path.clone());
    let key = save_scope_answer(ctx, identity, db, prep, lasting, elicitation).await?;
    Some((key, chosen))
}

/// A person's or head's allow for more than the call that asked.
struct LastingAllow {
    grant: AccessGrant,
    by_user: bool,
    chosen_folder: bool,
}

/// `None` when there is nothing to save. The answer then stays on its call,
/// whose retry runs once or is refused.
async fn lasting_allow(
    prep: &Prepared,
    settled: &Settlement,
    record: &Value,
) -> Option<LastingAllow> {
    let Settlement::Allow {
        scope: true,
        by_user,
    } = *settled
    else {
        return None;
    };
    if !presence::accepts(&prep.request, record) {
        return None;
    }
    let folder_choice::ScopeToSave {
        grant,
        chosen_folder,
    } = folder_choice::scope_to_save(prep, record, None)
        .await
        .ok()??;
    Some(LastingAllow {
        grant,
        by_user,
        chosen_folder,
    })
}

/// Save a lasting allow without its call. Returns the ask's call key once the
/// permission is saved and the ask is used up.
async fn save_scope_answer(
    ctx: &Arc<AppContext>,
    identity: &RouteIdentity,
    db: Arc<crate::db::DbMutex>,
    prep: Prepared,
    LastingAllow {
        grant,
        by_user,
        chosen_folder: _,
    }: LastingAllow,
    elicitation: String,
) -> Option<String> {
    log_consent(
        &identity.session,
        &identity.harness,
        ConsentEvent::Settled(&Settlement::Allow {
            scope: true,
            by_user,
        }),
        &elicitation,
        &prep.grant,
    );
    let ctx = Arc::clone(ctx);
    let identity = identity.clone();
    let (call_key, sweep) = tokio::task::spawn_blocking(move || {
        let holder = asks::new_holder();
        // Reuse the transactional claim, live-scope checks and current head
        // policy check. Consuming the claim runs no call-bound approvals.
        match apply_allow(
            &db,
            &ctx,
            &identity,
            &prep.key,
            &prep.call_key,
            &holder,
            &Permission::File(grant.clone()),
            None,
            true,
            by_user,
        ) {
            Ok(Applied::Run(_)) => {
                let journal = db.lock().ok().and_then(|conn| {
                    asks::consume_committed(&conn, &prep.key, &holder)
                        .ok()
                        .and_then(|(_, journal)| journal)
                });
                crate::db::store_journal::append(journal);
                let sweep = start_covered_ask_sweep(&identity, &grant, &prep.key, &elicitation);
                Some((prep.call_key, sweep))
            }
            Ok(_) => None,
            Err(error) => {
                crate::slog_warn!("consent late scope application failed: {error}");
                None
            }
        }
    })
    .await
    .ok()??;
    if let Some(sweep) = sweep {
        let _ = sweep.await;
    }
    Some(call_key)
}

/// A parked folder ask can settle after its caller has returned pending. Before
/// creating another card, recover any such approval that covers the new path.
async fn reconcile_covering_asks(
    call: &HeldCall,
    pending: &AccessGrant,
) -> Option<(String, Option<PathBuf>)> {
    let ctx = call.executor.actor_context(&call.identity.root)?;
    let scope = access_grants::scope_key(&call.identity);
    let records = with_db(call, move |conn, _| asks::for_scope(conn, &scope))
        .await
        .ok()?;
    let own_hash = args_hash(&call.identity, &call.tool, &call.arguments);
    for record in records {
        // Identical retries still own their terminal answer, and an active
        // waiter must retain its claim and original-call execution semantics.
        if record.key.args_hash == own_hash
            || LIVE_COVERABLE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .any(|live| live.key == record.key)
        {
            continue;
        }
        let Some((prep, elicitation)) = open_prepared(record) else {
            continue;
        };
        if !folder_choice::could_cover(&prep, pending) {
            continue;
        }
        if let Some(key) = reconcile_scope_answer(
            &ctx,
            &call.identity,
            prep,
            elicitation,
            false,
            Some(pending),
        )
        .await
        {
            return Some(key);
        }
    }
    None
}

/// On the first bind of a worker scope, re-send open asks under their original
/// call keys and poll once for approvals answered while AFT was down. Claimed
/// approvals from an earlier process are discarded, never reused.
pub fn reattach(ctx: &Arc<AppContext>, identity: &RouteIdentity, runtime: &tokio::runtime::Handle) {
    if !access_grants::alfonso_worker(identity) {
        return;
    }
    let scope = access_grants::scope_key(identity);
    let key = (scope.owner.clone(), scope.scope_ref.clone(), scope.epoch);
    if REATTACHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&key)
    {
        return;
    }
    let Some(db) = ctx.db() else {
        return;
    };
    let records = {
        let Ok(conn) = db.lock() else {
            return;
        };
        let Ok(records) = asks::for_scope(&conn, &scope) else {
            return;
        };
        for record in records
            .iter()
            .filter(|r| r.call_key.is_none() && !r.holder_is_live())
        {
            let _ = asks::discard(&conn, &record.key);
        }
        records
    };
    if transport().is_none()
        || !REATTACHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key)
    {
        return;
    }
    for record in records {
        // Binding a route restores its scope, not the command that an escape
        // card can approve. Only a live call may take that card back up.
        if record
            .pending
            .as_ref()
            .is_some_and(sandbox_escape::is_escape)
        {
            continue;
        }
        let Some((prep, elicitation)) = open_prepared(record) else {
            continue;
        };
        let ctx = Arc::clone(ctx);
        let identity = identity.clone();
        runtime.spawn(async move {
            reconcile_scope_answer(&ctx, &identity, prep, elicitation, true, None).await;
        });
    }
}

// Informational cards never hold a tool call. Serializing their updates keeps
// concurrent probes from publishing two cards or withdrawing an unrecorded id.
static MACOS_CARDS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn macos_request_params(folder: &str, program: &str, steps: &str) -> Value {
    json!({"kind":"macos_permission","folder":folder,"program":program,"steps":steps})
}

pub(super) fn macos_card(folder: &str, program: &str) -> Value {
    let steps = card_words::MACOS_STEPS.names(&[program]);
    let mut params = macos_request_params(folder, program, &steps.english);
    card_words::describe(&mut params, "steps", &steps);
    params
}

/// Withdraw macOS access cards from earlier builds without delaying route binds.
#[cfg(target_os = "macos")]
pub(super) fn start_macos_permission_cleanup(app: Arc<crate::context::App>, path: PathBuf) {
    tokio::spawn(async move {
        match tokio::task::spawn_blocking(move || app.open_db(&path)).await {
            Ok(Ok(db)) => {
                if let Err(error) = withdraw_macos_permission_cards(db).await {
                    log::warn!("macOS permission card startup cleanup failed: {error:?}");
                }
            }
            // The first part of AFT that met the damage has logged it.
            Ok(Err(error)) if crate::db::damage::told_in(&error.to_string()) => {}
            Ok(Err(error)) => {
                log::warn!("macOS permission card startup cleanup could not open database: {error}")
            }
            Err(error) => {
                log::warn!("macOS permission card startup cleanup worker failed: {error}")
            }
        }
    });
}

#[cfg(any(target_os = "macos", test, feature = "test-hooks"))]
pub async fn withdraw_macos_permission_cards(
    db: Arc<crate::db::DbMutex>,
) -> Result<usize, ConsentError> {
    use rusqlite::params;
    let transport =
        transport().ok_or_else(|| ConsentError::Unavailable("Cingulate is unavailable".into()))?;
    let _serial = MACOS_CARDS_LOCK.lock().await;
    let read_db = Arc::clone(&db);
    // The subc runtime has one thread. Even waiting for the shared database
    // mutex here would stop frame polling while startup recovery reads a page.
    let rows = tokio::task::spawn_blocking(move || {
        let conn = read_db
            .lock()
            .map_err(|e| ConsentError::Unavailable(e.to_string()))?;
        let mut statement = conn.prepare("SELECT folder,program,selector,project_root,session,elicitation_id FROM macos_permission_cards")
            .map_err(|e| ConsentError::Unavailable(e.to_string()))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|e| ConsentError::Unavailable(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| ConsentError::Unavailable(e.to_string()))
    })
    .await
    .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
    let mut withdrawn = 0;
    for (folder, program, scope, root, session, id) in rows {
        let had_id = id.is_some();
        let mut left_to_cingulate = false;
        let result: Result<(), ConsentError> = async {
            if let Some(id) = id {
                let scope = serde_json::from_str(&scope)
                    .map_err(|e| ConsentError::Unavailable(format!("invalid card scope: {e}")))?;
                let sent = tokio::time::timeout(
                    UNARY_TIMEOUT,
                    transport.call(ConsentCall {
                        scope,
                        project_root: root.into(),
                        session,
                        method: "consent.withdraw",
                        params: json!({"elicitation_id": id}),
                        timeout: UNARY_TIMEOUT,
                    }),
                )
                .await
                .map_err(|_| {
                    ConsentError::Unavailable("macOS permission card withdrawal timed out".into())
                })?;
                match sent {
                    Ok(_) => {}
                    // The session that filed the card has ended, so the card
                    // can never be withdrawn under its scope; Cingulate
                    // settles the asks of an ended scope itself. Drop the
                    // record instead of retrying it at every start.
                    Err(ConsentError::ScopeGone(detail)) => {
                        left_to_cingulate = true;
                        log::info!(
                            "macOS permission card for {folder} left to Cingulate: its scope ended ({detail})"
                        );
                    }
                    Err(error) => return Err(error),
                }
            }
            let delete_db = Arc::clone(&db);
            let delete_folder = folder.clone();
            tokio::task::spawn_blocking(move || {
                delete_db.lock()
                    .map_err(|e| ConsentError::Unavailable(e.to_string()))?
                    .execute(
                        "DELETE FROM macos_permission_cards WHERE folder=?1 AND program=?2",
                        params![delete_folder, program],
                    )
                    .map_err(|e| ConsentError::Unavailable(e.to_string()))
            })
            .await
            .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => withdrawn += usize::from(had_id && !left_to_cingulate),
            Err(error) => {
                log::warn!("macOS permission card withdrawal failed for {folder}: {error:?}")
            }
        }
    }
    log::info!("macOS permission cards withdrawn at startup: {withdrawn}");
    Ok(withdrawn)
}

pub async fn macos_permissions(
    db: Arc<crate::db::DbMutex>,
    identity: RouteIdentity,
    observations: Vec<crate::bounded_io::PermissionObservation>,
) -> Result<(), ConsentError> {
    use rusqlite::{params, OptionalExtension};
    if !matches!(
        access_grants::ask_route(&identity),
        AskRoute::Consent { .. }
    ) {
        return Ok(());
    }
    let Some(transport) = transport() else {
        return Err(ConsentError::Unavailable("Cingulate is unavailable".into()));
    };
    let _serial = MACOS_CARDS_LOCK.lock().await;
    let stamp = identity.scope.as_ref().expect("consent route is stamped");
    let program = crate::pinned_executable::listed_name();
    for observation in observations {
        let folder = observation.folder.to_string_lossy().into_owned();
        let read_db = Arc::clone(&db);
        let read_folder = folder.clone();
        let read_stamp = stamp.clone();
        let read_identity = identity.clone();
        let readable = observation.readable;
        let row: Option<(String, String, String, Option<String>)> = tokio::task::spawn_blocking(move || {
            let conn = read_db
                .lock()
                .map_err(|e| ConsentError::Unavailable(e.to_string()))?;
            if !readable {
                // The existing database column is not a wire idempotency key:
                // informational cards use only the folder/program pair.
                conn.execute("INSERT OR IGNORE INTO macos_permission_cards(folder,program,call_key,selector,project_root,session) VALUES (?1,?2,'',?3,?4,?5)", params![read_folder,program,serde_json::to_string(&selector(&read_stamp)).expect("selector serializes"),read_identity.project_root.to_string_lossy(),read_identity.session])
                    .map_err(|e| ConsentError::Unavailable(e.to_string()))?;
            }
            conn.query_row("SELECT selector,project_root,session,elicitation_id FROM macos_permission_cards WHERE folder=?1 AND program=?2", params![read_folder,program], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()
                .map_err(|e| ConsentError::Unavailable(e.to_string()))
        })
        .await
        .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
        let Some((scope, root, session, id)) = row else {
            continue;
        };
        let scope: ScopeSelector =
            serde_json::from_str(&scope).map_err(|e| ConsentError::Unavailable(e.to_string()))?;
        // Cingulate deduplicates informational cards by (folder, program), not
        // call_key. If consent.request lost its response, resending that pair
        // recovers the open elicitation id. A folder that can now be read uses
        // that id to withdraw its existing card.
        let id = match id {
            Some(id) => id,
            None => {
                let request = ConsentCall {
                    scope: scope.clone(),
                    project_root: PathBuf::from(&root),
                    session: session.clone(),
                    method: "consent.request",
                    params: macos_card(&folder, program),
                    timeout: UNARY_TIMEOUT,
                };
                let result = card_words::file(&*transport, request, |call| async {
                    tokio::time::timeout(UNARY_TIMEOUT, transport.call(call))
                        .await
                        .map_err(|_| {
                            ConsentError::Unavailable(
                                "macOS permission card request timed out".into(),
                            )
                        })?
                })
                .await;
                let result = match result {
                    Err(error @ ConsentError::Refused { .. }) if matches!(&error, ConsentError::Refused { code, .. } if code == "access_macos_only" || code == "access_informational") =>
                    {
                        // access_macos_only and access_informational cannot
                        // produce a permission answer. Remove the unpublished
                        // local row and preserve the named refusal for logging,
                        // without changing the tool's macos_permission_denied result.
                        let delete_db = Arc::clone(&db);
                        let delete_folder = folder.clone();
                        tokio::task::spawn_blocking(move || {
                            delete_db.lock().map_err(|e| ConsentError::Unavailable(e.to_string()))?.execute("DELETE FROM macos_permission_cards WHERE folder=?1 AND program=?2 AND elicitation_id IS NULL", params![delete_folder,program])
                                .map_err(|e| ConsentError::Unavailable(e.to_string()))
                        })
                        .await
                        .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
                        return Err(error);
                    }
                    result => result?,
                };
                let id = decode_elicitation_id(&result)?;
                let update_db = Arc::clone(&db);
                let update_folder = folder.clone();
                let update_id = id.clone();
                tokio::task::spawn_blocking(move || {
                    update_db.lock().map_err(|e| ConsentError::Unavailable(e.to_string()))?.execute("UPDATE macos_permission_cards SET elicitation_id=?3 WHERE folder=?1 AND program=?2", params![update_folder,program,update_id])
                        .map_err(|e| ConsentError::Unavailable(e.to_string()))
                })
                .await
                .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
                id
            }
        };
        if observation.readable {
            tokio::time::timeout(
                UNARY_TIMEOUT,
                transport.call(ConsentCall {
                    scope,
                    project_root: root.into(),
                    session,
                    method: "consent.withdraw",
                    params: json!({"elicitation_id":id}),
                    timeout: UNARY_TIMEOUT,
                }),
            )
            .await
            .map_err(|_| {
                ConsentError::Unavailable("macOS permission card withdrawal timed out".into())
            })??;
            let delete_db = Arc::clone(&db);
            tokio::task::spawn_blocking(move || {
                delete_db
                    .lock()
                    .map_err(|e| ConsentError::Unavailable(e.to_string()))?
                    .execute(
                        "DELETE FROM macos_permission_cards WHERE folder=?1 AND program=?2",
                        params![folder, program],
                    )
                    .map_err(|e| ConsentError::Unavailable(e.to_string()))
            })
            .await
            .map_err(|e| ConsentError::Unavailable(e.to_string()))??;
        }
    }
    Ok(())
}
