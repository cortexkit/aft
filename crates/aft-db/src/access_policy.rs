//! Route-local filesystem authority. Resolution belongs to the caller; every
//! resolved target is decided here before a tool mutates it or a shell launches.

pub mod directory_scope;
pub use directory_scope::directory_scope;
pub mod environment;
pub mod project_controls;
mod relative_tail;

use aft_base::cortexkit_data::{self, AgentWorkspace, Floor as DataFloor};

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::config::{Config, OutsideProject};
use crate::login_files::{closed_to_escapes, LoginFloor};
use crate::sandbox_profile::{SandboxDataPolicy, SandboxProfile, SandboxProfileError};

thread_local! {
    static REQUEST_SCOPE: std::cell::RefCell<Option<CallScope>> = const { std::cell::RefCell::new(None) };
    static SCOPE_GRANTS_DENIAL: std::cell::Cell<Option<ScopeGrantsDenial>> = const { std::cell::Cell::new(None) };
}

/// Bind saved-grant eligibility to the authenticated caller. Nested work cannot
/// restore authority withheld by an outer caller, including during traversal.
pub fn scope_grants_guard(denial: Option<ScopeGrantsDenial>) -> ScopeGrantsGuard {
    ScopeGrantsGuard(
        SCOPE_GRANTS_DENIAL.with(|slot| slot.replace(slot.get().or(denial))),
        std::marker::PhantomData,
    )
}

pub struct ScopeGrantsGuard(
    Option<ScopeGrantsDenial>,
    std::marker::PhantomData<*const ()>,
);

impl Drop for ScopeGrantsGuard {
    fn drop(&mut self) {
        SCOPE_GRANTS_DENIAL.with(|slot| slot.set(self.0));
    }
}

pub fn scope_grants_denial() -> Option<ScopeGrantsDenial> {
    SCOPE_GRANTS_DENIAL.with(std::cell::Cell::get)
}

/// The scope whose saved permissions a call uses, and whether its caller is a
/// worker. The daemon sends a stamp with every call that names the session
/// behind it and what kind of session that is. It authenticates the stamp, so
/// no caller can choose what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallScope {
    key: crate::db::access_grants::ScopeKey,
    worker: bool,
}

impl CallScope {
    /// `worker` has to come from the call's stamp, not from the database: the
    /// row that names a worker can be missing, and a worker's limits must hold
    /// without it.
    pub fn attested(key: crate::db::access_grants::ScopeKey, worker: bool) -> Self {
        Self { key, worker }
    }

    pub fn is_attested_worker(&self) -> bool {
        self.worker
    }

    pub fn into_key(self) -> crate::db::access_grants::ScopeKey {
        self.key
    }
}

impl std::ops::Deref for CallScope {
    type Target = crate::db::access_grants::ScopeKey;

    fn deref(&self) -> &Self::Target {
        &self.key
    }
}

/// A scope without a stamp, as many tests use it. Only its database row can
/// then say that it is a worker's.
#[cfg(any(test, feature = "test-support"))]
impl From<crate::db::access_grants::ScopeKey> for CallScope {
    fn from(key: crate::db::access_grants::ScopeKey) -> Self {
        Self::attested(key, false)
    }
}

pub struct ScopeGuard(Option<CallScope>, std::marker::PhantomData<*const ()>);

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        REQUEST_SCOPE.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}

pub fn with_scope<R>(scope: Option<impl Into<CallScope>>, run: impl FnOnce() -> R) -> R {
    let _restore = scope_guard(scope);
    run()
}

pub fn scope_guard(scope: Option<impl Into<CallScope>>) -> ScopeGuard {
    ScopeGuard(
        REQUEST_SCOPE.with(|slot| slot.replace(scope.map(Into::into))),
        std::marker::PhantomData,
    )
}

pub fn current_scope() -> Option<CallScope> {
    REQUEST_SCOPE.with(|slot| slot.borrow().clone())
}

/// Whether the call on this thread is a worker's by its stamp, see
/// [`CallScope`].
pub fn called_by_attested_worker() -> bool {
    REQUEST_SCOPE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(CallScope::is_attested_worker)
    })
}

pub fn scope_matches(scope: &Option<CallScope>) -> bool {
    REQUEST_SCOPE.with(|slot| *slot.borrow() == *scope)
}

/// Published crate sources (registry and git dependencies) and toolchains:
/// immutable package sources a worker reads when changing code against them.
/// Each entry is the home's environment variable, its default directory under
/// the user's home, and the subtree inside that home that may be read. The rest
/// of each home (credentials, config, `git/db`, registry cache and index) is not
/// granted.
const WORKER_RUST_ROOTS: [(&str, &str, &str); 3] = [
    ("CARGO_HOME", ".cargo", "registry/src"),
    ("CARGO_HOME", ".cargo", "git/checkouts"),
    ("RUSTUP_HOME", ".rustup", "toolchains"),
];

/// The built-in read grants for Rust library sources that every live worker
/// and main agent gets without asking. The daemon instance finds these roots in the
/// daemon's own environment, never a caller's. A root is pinned to its real directory the
/// first time it resolves, so later symlink changes cannot widen a grant. A
/// root that does not exist yet (no crate downloaded on a fresh machine) is
/// retried on the next policy build instead of being skipped until AFT
/// restarts.
pub(crate) struct WorkerRustSources {
    /// Finds a home directory from its environment variable name and its
    /// default directory under the user's home.
    locate_home: Box<dyn Fn(&str, &str) -> Option<PathBuf> + Send + Sync>,
    resolved: std::sync::Mutex<[Option<AccessGrant>; 3]>,
}

impl WorkerRustSources {
    fn new(locate_home: impl Fn(&str, &str) -> Option<PathBuf> + Send + Sync + 'static) -> Self {
        Self {
            locate_home: Box::new(locate_home),
            resolved: std::sync::Mutex::new([None, None, None]),
        }
    }

    /// The roots found from this daemon's environment.
    fn daemon() -> &'static Self {
        static DAEMON: std::sync::LazyLock<WorkerRustSources> = std::sync::LazyLock::new(|| {
            WorkerRustSources::new(|variable, default| {
                crate::environment::non_empty_os_var(variable)
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .or_else(|| std::env::var_os("USERPROFILE"))
                            .map(|home| PathBuf::from(home).join(default))
                    })
            })
        });
        &DAEMON
    }

    fn grants(&self) -> Vec<AccessGrant> {
        let mut resolved = self
            .resolved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (slot, (variable, default, subtree)) in resolved.iter_mut().zip(WORKER_RUST_ROOTS) {
            if slot.is_none() {
                *slot = (self.locate_home)(variable, default)
                    .and_then(|root| resolve_worker_rust_root(&root, subtree));
            }
        }
        resolved.iter().flatten().cloned().collect()
    }
}

fn resolve_worker_rust_root(root: &Path, subtree: &str) -> Option<AccessGrant> {
    // The root is retried while it is missing, and a worker shell can write in
    // the Cargo cache, so it could create the subtree as a symlink to another
    // project before the next policy build. Grant only a real directory reached
    // without following any link below the configured home.
    let joined = root.join(subtree);
    if !no_symlink_below(root, &joined) {
        return None;
    }
    let path = joined.canonicalize().ok()?;
    path.is_dir().then(|| AccessGrant {
        path: crate::path_identity::normalize_path(&path),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    })
}

/// True when every component of `path` below `root` exists and is a real
/// directory, not a symlink or junction. `root` itself may be a link (a moved
/// CARGO_HOME is normal); only what sits inside it must be genuine.
fn no_symlink_below(root: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in rest.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            _ => return false,
        }
    }
    true
}

/// What a call without a route of its own means in this process. The two
/// kinds of process differ, so whoever creates the shared `App` names one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallHost {
    /// The standalone process, a CLI command or a library caller. The host
    /// that sends a request applies its own rules, so AFT asks nobody.
    /// Requests of OpenCode and Pi still get an explicit route.
    Standalone,
    /// The daemon's module. Every call arrives on an authenticated connection
    /// that names its route. A call without one lost it on the way, so nothing
    /// may be allowed in the person's name.
    Daemon,
}

impl CallHost {
    /// The route that counts for a call with `route` installed.
    pub fn effective_route(self, route: AskRoute) -> AskRoute {
        match (self, route) {
            (Self::Standalone, AskRoute::Missing) => AskRoute::Lowered,
            (_, route) => route,
        }
    }
}

/// Who answers an `ask` decision for the call running on this thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskRoute {
    /// Nothing named a route on this thread. [`CallHost::effective_route`]
    /// says what that means in this process.
    Missing,
    /// CLI/library callers without a host retain their configured legacy access.
    Lowered,
    /// A trusted plugin presents engine-generated asks and echoes approved IDs.
    Plugin {
        scope: plugin::Scope,
        once: Vec<AccessGrant>,
    },
    /// An untrusted consumer may approve capabilities only over reverse calls.
    Elicitation { once: Vec<AccessGrant> },
    /// No permission UI is available on this route.
    Deny,
    /// An Alfonso agent or its codemode program, identified by a scope stamp
    /// authenticated by Prefrontal:
    /// an `ask` refuses with `access_ask_required`
    /// so the subc layer can put the question to Cingulate. `once` holds the
    /// capabilities an `allow_once` answer approved for this one dispatch.
    Consent {
        once: Vec<AccessGrant>,
        /// Identifies the saved launch whose grants need restoration. Until
        /// restored, those grants may explain refusals but cannot authorize access.
        launch: Option<crate::db::remote_exec::PolicyKey>,
    },
    /// A worker program's call: its run cannot request consent, so an `ask`
    /// refuses with [`PERMISSION_ASK_UNAVAILABLE`],
    /// naming the permission and the path. Allow and deny decisions are
    /// unaffected.
    Unavailable,
    /// A fork call (tool-provider/v1 `fork_id`) to the read-only tool `tool`:
    /// it must never ask the person, so an `ask` refuses with
    /// `fork_call_refused {tool, reason: "approval_required"}` and no card is
    /// raised. Allow and deny decisions are unaffected.
    Fork { tool: String },
}

/// Refusal for a codemode call that would need a permission ask.
pub const PERMISSION_ASK_UNAVAILABLE: &str = "permission_ask_unavailable";

/// The refusal for an `ask` on a route that cannot put the question to anyone:
/// [`AskRoute::Unavailable`] (a codemode program) or [`AskRoute::Fork`]. Any
/// other route answers `None`.
pub fn unasked_refusal(
    route: &AskRoute,
    req_id: &str,
    original: &Path,
    identity: &Path,
    operation: AccessOperation,
) -> Option<crate::protocol::Response> {
    match route {
        AskRoute::Unavailable => {
            let verb = match operation {
                AccessOperation::Read => "read",
                AccessOperation::Write => "write",
            };
            Some(crate::protocol::Response::error_with_data(
                req_id,
                PERMISSION_ASK_UNAVAILABLE,
                format!(
                    "{verb} access to '{}' needs permission, and a codemode program can't ask for it",
                    original.display()
                ),
                serde_json::json!({"permission": operation, "resource": identity}),
            ))
        }
        AskRoute::Fork { tool } => {
            let error =
                cortexkit_role_tool_provider::errors::fork_call_refused(tool, "approval_required");
            Some(crate::protocol::Response::error_with_data(
                req_id,
                &error.code,
                error.message,
                serde_json::json!({"detail": error.detail}),
            ))
        }
        _ => None,
    }
}

pub mod linked_worktree;
#[path = "access_policy_plugin.rs"]
pub mod plugin;
pub mod project_folders;
pub use aft_base::prefrontal;

#[path = "access_policy_temp.rs"]
pub mod temp;

/// The ask route of a call and whether it runs for a head, taken along to a
/// thread that finishes the call.
pub struct CapturedAskRoute(
    AskRoute,
    linked_worktree::CapturedHeadScope,
    PersonalOutside,
);
pub struct InstalledAskRoute {
    _guard: AskRouteGuard,
    _head: linked_worktree::HeadScopeGuard,
}

pub fn capture_ask_route() -> CapturedAskRoute {
    CapturedAskRoute(
        current_ask_route(),
        linked_worktree::capture_head_scope(),
        PERSONAL_OUTSIDE.get(),
    )
}

impl CapturedAskRoute {
    pub fn install(self) -> InstalledAskRoute {
        InstalledAskRoute {
            _guard: install_ask_route(Some(self.0), self.2),
            _head: self.1.install(),
        }
    }
}

pub fn finish_plugin_response(
    scope: &plugin::Scope,
    once: &[AccessGrant],
    preview: bool,
    mut response: crate::protocol::Response,
) -> crate::protocol::Response {
    if !once.is_empty()
        && (preview || response.data["code"] == "permission_required")
        && response.data.get("permissions_continuation").is_none()
    {
        response.data["permissions_continuation"] =
            serde_json::json!(plugin::continuation(scope, once));
    }
    response
}

pub fn finish_current_plugin_response(
    response: crate::protocol::Response,
) -> crate::protocol::Response {
    match current_ask_route() {
        AskRoute::Plugin { scope, once } => finish_plugin_response(&scope, &once, false, response),
        _ => response,
    }
}

/// Internal refusal code for an `ask` that must go to Cingulate. The subc
/// layer turns it into a held call; it never reaches the agent as-is.
pub const ACCESS_ASK_REQUIRED: &str = "access_ask_required";

/// Whether `response` asks for access instead of failing: a plugin host's
/// outside-access ask (`permission_required` with the `asks` the host prompts
/// with, then retries) or a worker call held for consent through Cingulate
/// (`access_ask_required`). A handler that folds errors into a phase failure
/// or a batch entry must return such a response unchanged, or nobody can be
/// asked and the call can never run. A fork call's refusal in place of an ask
/// (`fork_call_refused`) is kept whole the same way, so the caller gets the
/// refusal rather than a partial result.
pub fn is_access_request(response: &crate::protocol::Response) -> bool {
    matches!(
        response
            .data
            .get("code")
            .and_then(serde_json::Value::as_str),
        Some(
            crate::protocol::ERROR_PERMISSION_REQUIRED
                | ACCESS_ASK_REQUIRED
                | cortexkit_role_tool_provider::errors::FORK_CALL_REFUSED
        )
    )
}

/// Whether `response` keeps the caller away from the path it is about, by a
/// refusal or by a question. A listing leaves such a match out and counts it:
/// nobody named the file, so it must not fail the listing or put a card for
/// each file in front of the person. A read that failed is something else.
pub fn closes_path(response: &crate::protocol::Response) -> bool {
    is_access_request(response)
        || matches!(
            response
                .data
                .get("code")
                .and_then(serde_json::Value::as_str),
            Some(
                "denied_floor"
                    | "unsafe_temp_path"
                    | "path_outside_root"
                    | "path_access_denied"
                    | PERMISSION_ASK_UNAVAILABLE
            )
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PersonalOutside {
    None,
    OpenCode,
    Pi { read_only: bool },
}

/// Route-specific outside behavior captured before sending a policy build to
/// another thread. This does not carry grants or change the calling scope.
#[derive(Clone, Copy)]
pub struct OutsideRoutePolicy(PersonalOutside);

pub fn capture_outside_route_policy() -> OutsideRoutePolicy {
    OutsideRoutePolicy(PERSONAL_OUTSIDE.get())
}

thread_local! {
    static ASK_ROUTE: std::cell::RefCell<Option<AskRoute>> = const { std::cell::RefCell::new(None) };
    static ASK_ROUTE_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PERSONAL_OUTSIDE: std::cell::Cell<PersonalOutside> = const { std::cell::Cell::new(PersonalOutside::None) };
}

pub struct AskRouteGuard(
    Option<AskRoute>,
    PersonalOutside,
    std::marker::PhantomData<*const ()>,
);

impl Drop for AskRouteGuard {
    fn drop(&mut self) {
        ASK_ROUTE_GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
        ASK_ROUTE.with(|slot| {
            slot.replace(self.0.take());
        });
        PERSONAL_OUTSIDE.set(self.1);
    }
}

pub fn ask_route_guard(route: Option<AskRoute>) -> AskRouteGuard {
    install_ask_route(route, PersonalOutside::None)
}

/// A personal OpenCode call must consult the host's rules even where the AFT
/// setting allows outside access. Use the same path gate and one-call grants
/// as for an explicit outside ask; a configured or hard denial still wins.
pub fn personal_opencode_ask_route(once: Vec<AccessGrant>) -> AskRouteGuard {
    install_ask_route(
        Some(AskRoute::Elicitation { once }),
        PersonalOutside::OpenCode,
    )
}

/// A personal Pi call can use the user's configured outside allowance without
/// gaining access to saved permissions that belong to an Alfonso scope.
pub fn personal_pi_ask_route(once: Vec<AccessGrant>, read_only: bool) -> AskRouteGuard {
    install_ask_route(
        Some(AskRoute::Elicitation { once }),
        PersonalOutside::Pi { read_only },
    )
}

fn install_ask_route(route: Option<AskRoute>, personal_outside: PersonalOutside) -> AskRouteGuard {
    ASK_ROUTE_GENERATION.with(|generation| generation.set(generation.get().wrapping_add(1)));
    AskRouteGuard(
        ASK_ROUTE.with(|slot| slot.replace(route)),
        PERSONAL_OUTSIDE.replace(personal_outside),
        std::marker::PhantomData,
    )
}

pub fn ask_route_generation() -> u64 {
    ASK_ROUTE_GENERATION.with(|generation| generation.get())
}

pub fn current_ask_route() -> AskRoute {
    ASK_ROUTE
        .with(|slot| slot.borrow().clone())
        .unwrap_or(AskRoute::Missing)
}

/// Whether the call comes from a trusted plugin over its own connection. Only
/// such a call may carry fields that the plugin adds and an agent doesn't see.
pub fn called_by_plugin() -> bool {
    ASK_ROUTE.with(|slot| matches!(slot.borrow().as_ref(), Some(AskRoute::Plugin { .. })))
}

/// The route of a trusted plugin's call, for tests of what only a plugin may do.
#[cfg(any(test, feature = "test-support"))]
pub fn plugin_call_for_test() -> AskRouteGuard {
    let connection = std::sync::Arc::new(());
    ask_route_guard(Some(AskRoute::Plugin {
        scope: plugin::Scope::new(&connection, "plugin-call"),
        once: Vec::new(),
    }))
}

fn route_requires_ask_refusal(allow_head_read: bool) -> bool {
    ASK_ROUTE.with(|slot| match slot.borrow().as_ref() {
        Some(AskRoute::Fork { .. } | AskRoute::Deny) => true,
        Some(AskRoute::Unavailable) => !allow_head_read,
        _ => false,
    })
}

impl AccessGrant {
    pub fn covers_kind(&self, operation: AccessOperation, path: &Path, kind: GrantKind) -> bool {
        self.covers(operation, path) && (self.kind == GrantKind::Subtree || kind == GrantKind::File)
    }
    /// Whether this capability lets `operation` touch `path`. Write implies
    /// read, and a subtree matches by whole path component, on Windows
    /// without regard to letter case.
    pub fn covers(&self, operation: AccessOperation, path: &Path) -> bool {
        (self.operation == AccessOperation::Write || operation == AccessOperation::Read)
            && match self.kind {
                GrantKind::File => same_permission_path(path, &self.path),
                GrantKind::Subtree => permission_reaches(path, &self.path),
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessOperation {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDecision {
    Allow,
    Ask,
    Deny(AccessDenial),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDenial {
    Floor,
    ProjectControl,
    ProjectControlUnverified(std::io::ErrorKind, Option<i32>),
    /// This control folder has too many entries to look for links in it.
    ProjectControlTooLarge(PathBuf),
    OutsideRoots,
    ReadOnly,
    UnsafeTemp(temp::TempDenial),
    ScopeGrants(ScopeGrantsDenial),
}

/// Why an authenticated connection cannot use the agent's saved scope grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeGrantsDenial {
    Flow,
    UnknownScopeKind,
    NotSessionHost,
}

/// What a route does with a path outside every one of its roots.
///
/// The user-facing spelling is `file_access.outside_project`:
/// [`OutsideRoots::from_config`] is the baseline. A main agent's file reads
/// can have a separate allowance without changing writes or delegation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutsideRoots {
    /// An outside path that would ask can proceed without a question.
    Allow,
    /// An outside path takes the route's ask path. This is the default.
    #[default]
    Ask,
    /// An outside path that no floor, grant or other explicit allowance
    /// already decided is refused with `path_outside_root` instead of asked.
    /// Checks that follow symlinks resolve them before comparing with the
    /// root, so a link cannot lead out of it; write-location checks keep the
    /// final component and judge the link itself. The standalone exemptions
    /// (a linked worktree's main checkout, system temp scratch) do not apply.
    Deny,
}

impl OutsideRoots {
    /// Map the user setting without granting the main agent's read allowance.
    pub fn from_config(config: &Config) -> Self {
        Self::for_route(config, capture_outside_route_policy())
    }

    fn for_route(config: &Config, route: OutsideRoutePolicy) -> Self {
        match config.file_access.outside_project {
            OutsideProject::Allow if route.0 == PersonalOutside::OpenCode => Self::Ask,
            OutsideProject::Allow => Self::Allow,
            OutsideProject::AskToChange | OutsideProject::Ask
                if matches!(route.0, PersonalOutside::Pi { .. })
                    && !config.pi_external_access_ask =>
            {
                Self::Allow
            }
            OutsideProject::AskToChange | OutsideProject::Ask => Self::Ask,
            OutsideProject::Refuse => Self::Deny,
        }
    }

    /// The rule for one request: an untrusted route may force deny for its
    /// own requests even when the configured rule asks.
    pub fn for_request(config: &Config, forced: bool) -> Self {
        if forced {
            Self::Deny
        } else {
            Self::from_config(config)
        }
    }

    /// The policy decision for an outside path. Without a project root
    /// there is no root to be outside of, so a configured deny has nothing
    /// to refuse and outside paths keep the ask path.
    fn decision(self, has_project_root: bool) -> AccessDecision {
        match self {
            Self::Allow => AccessDecision::Allow,
            Self::Deny if has_project_root => AccessDecision::Deny(AccessDenial::OutsideRoots),
            Self::Ask | Self::Deny => AccessDecision::Ask,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    FullAccess,
    #[default]
    Ask,
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    File,
    Subtree,
}

/// Canonical path capabilities supplied by the route owner. Persistence and
/// consent cannot override denied credential paths, read_deny, or private stores.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccessGrant {
    pub path: PathBuf,
    pub kind: GrantKind,
    #[serde(rename = "mode")]
    pub operation: AccessOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadPolicy {
    Allow,
    NotHeld,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloorRule {
    CredentialPath,
    CortexkitModuleData,
    CortexkitBusDataWrite,
    CortexkitDatabase,
    CortexkitCredential,
    CortexkitModuleState,
    /// The runners' folder of saved tool outputs.
    SavedOutputs,
    AftStorage,
    #[cfg(unix)]
    SessionStore,
    SubcConnection,
    ConfiguredReadDeny,
    TaskEnvironment,
    PolicyFloor,
}

impl FloorRule {
    pub fn label(self) -> &'static str {
        match self {
            Self::CredentialPath => "credential_path",
            Self::CortexkitModuleData => "cortexkit_module_data",
            Self::CortexkitBusDataWrite => "cortexkit_bus_data_write",
            Self::CortexkitDatabase => "cortexkit_database",
            Self::CortexkitCredential => "cortexkit_credential",
            Self::CortexkitModuleState => "cortexkit_module_state",
            Self::SavedOutputs => "saved_outputs",
            Self::AftStorage => "aft_storage",
            #[cfg(unix)]
            Self::SessionStore => "session_store",
            Self::SubcConnection => "subc_connection",
            Self::ConfiguredReadDeny => "configured_read_deny",
            Self::TaskEnvironment => "task_environment",
            Self::PolicyFloor => "policy_floor",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::CredentialPath => "credential path",
            Self::CortexkitModuleData => {
                "module data store under ~/.local/share/cortexkit/<module>"
            }
            Self::CortexkitBusDataWrite => "read-only CortexKit message-bus data",
            Self::CortexkitDatabase => "CortexKit database file",
            Self::CortexkitCredential => "CortexKit credential file",
            Self::CortexkitModuleState => {
                "module state store under ~/.local/state/cortexkit/<module>"
            }
            Self::SavedOutputs => "saved tool outputs of the CortexKit runners",
            Self::AftStorage => "AFT storage directory",
            #[cfg(unix)]
            Self::SessionStore => "session storage directory",
            Self::SubcConnection => "subc connection credentials",
            Self::ConfiguredReadDeny => "configured sandbox read deny",
            Self::TaskEnvironment => "private bash task environment",
            Self::PolicyFloor => "protected filesystem path",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyFloor {
    pub path: PathBuf,
    pub rule: FloorRule,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FloorView {
    /// A file tool opens the path itself: every floor counts.
    FileTools,
    /// A question about a path, a saved permission, or a command's target.
    /// Commands reach the person's logins under the sandbox's own rules, so
    /// only those of [`closed_to_escapes`] count.
    Capability,
    /// The grants of a sandboxed command.
    Shell,
}

#[derive(Clone, Copy)]
enum PathCheck<'a> {
    Unresolved,
    Resolved,
    NetworkShare,
    Walk(&'a aft_base::live_db_files::WalkSidecarRefresh),
    DelegatedCapability,
}

/// Whether the decision on this thread is being made by name alone (see
/// [`AccessPolicy::decide_read_by_path`]), and whether it found it needs the
/// file after all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathOnly {
    Off,
    On,
    NeedsFile,
}

thread_local! {
    static PATH_ONLY: std::cell::Cell<PathOnly> = const { std::cell::Cell::new(PathOnly::Off) };
}

/// Make a decision without reading anything from disk, and tell whether it
/// would have needed the file.
fn by_path_alone(decide: impl FnOnce() -> AccessDecision) -> (AccessDecision, bool) {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            PATH_ONLY.with(|state| state.set(PathOnly::Off));
        }
    }
    PATH_ONLY.with(|state| state.set(PathOnly::On));
    let _restore = Restore;
    let decision = decide();
    let needs_file = PATH_ONLY.with(std::cell::Cell::get) == PathOnly::NeedsFile;
    (decision, needs_file)
}

pub(crate) use crate::error::aft_storage_denial_message;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPolicy {
    personal_pi_outside: bool,
    pub roots: Vec<PathBuf>,
    pub mode: ApprovalMode,
    /// The baseline for paths outside every root. A host that asks about
    /// outside folders itself (OpenCode, Pi) is an [`AskRoute`], and what it
    /// approved for one call is there too, not here.
    pub outside: AccessDecision,
    allow_outside_file_reads: bool,
    allow_personal_file_reads: bool,
    pub absolute_floor: Vec<PathBuf>,
    /// Every listed login of the person, for file tools only.
    logins: LoginFloor,
    floor_rules: Vec<PolicyFloor>,
    close_cortexkit_data: bool,
    /// Built-in protected paths only. User read_deny retains the native shell's
    /// existing read-only restriction rather than denying the enclosing write root.
    pub shell_write_floor: Vec<PathBuf>,
    pub private_stores: SandboxDataPolicy,
    pub grants: Vec<AccessGrant>,
    /// Built-in library reads are ordinary policy, not saved approvals.
    library_read_grants: Vec<AccessGrant>,
    worker: bool,
    protects_project_controls: bool,
    pub scope_grants_denial: Option<ScopeGrantsDenial>,
    /// Shell-only configured write exceptions; they do not grant access to private stores.
    pub shell_write_allow: Vec<PathBuf>,
    /// Checkouts that live inside a private store but hold project code, not
    /// private data: Alfonso's worker worktrees. They leave the private-store
    /// floor and fall back to the ordinary outside-root rules, so a head can
    /// review a worker's files without applying data-folder filename rules
    /// to repository fixtures.
    pub private_store_carveouts: Vec<PathBuf>,
    /// The agent's working folder that this session's project is or lies in.
    /// It leaves the private-store floor like a checkout, but for this session
    /// only. It is no checkout pool, so it never takes part in deciding which
    /// worker owns a checkout.
    own_workspace: Option<AgentWorkspace>,
    /// Standalone scratch allowances; never override floors or hard restriction.
    pub standalone_temp_roots: Vec<PathBuf>,
    pub standalone_temp_guard_roots: Vec<PathBuf>,
    pub standalone_managed_temp_roots: Vec<PathBuf>,
    pub standalone_owned_scratch: bool,
    /// The temp fields above hold a main agent's allowance. Its guards then
    /// leave project access and narrow permissions alone. A permission for a
    /// whole shared temp folder still keeps the guards.
    head_temp: bool,
    /// Admit SQLite files in the temp guards. Only `delete_file` sets this: it
    /// must then find that no process uses the files before it deletes one.
    pub delete_checks_open_files: bool,
    /// Native host compatibility roots, not additional shell write roots.
    pub standalone_main_roots: Vec<PathBuf>,
    linked_worktrees: Option<linked_worktree::Project>,
    /// Folders the person approved for the project of the calling main agent.
    project_folders: Vec<PathBuf>,
    /// The folders where the runners save the whole text of cut tool results.
    /// Every session's outputs lie there, so only a read of one file that was
    /// found to belong to the calling session gets past this floor.
    saved_outputs: Vec<PathBuf>,
}

/// The rule for paths outside a worker's checkout, given the person's
/// setting. `allow` counts for main agents only: a worker still asks, and its
/// head answers. Every worker's policy takes its rule from here through
/// [`AccessPolicy::limit_to_worker`], for file tools, for the files that a call
/// opens later and for the folder questions of shell commands, so no other
/// place decides it.
fn worker_outside(setting: AccessDecision) -> AccessDecision {
    match setting {
        AccessDecision::Allow => AccessDecision::Ask,
        stricter => stricter,
    }
}

fn worker_checkout_location(path: &Path, bases: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    let bases = bases.to_vec();
    crate::bounded_io::run(path, None, move |path| {
        // Find the checkouts base before resolving anything below it. A checkout
        // entry can be a symlink whose target is at a different depth.
        let ancestors: Vec<_> = path.ancestors().collect();
        Ok(ancestors.into_iter().rev().find_map(|ancestor| {
            let base = bases
                .iter()
                .find(|base| base.as_path() == ancestor)
                .or_else(|| {
                    let resolved = aft_base::policy_path::canonicalize_lenient(ancestor)?;
                    let resolved = crate::path_identity::normalize_path(&resolved);
                    bases
                        .iter()
                        .find(|base| base.as_path() == resolved.as_path())
                })?;
            let relative = path.strip_prefix(ancestor).ok()?;
            Some((base.clone(), relative.to_path_buf()))
        }))
    })
    .ok()
    .flatten()
}

impl AccessPolicy {
    pub fn set_linked_worktrees(&mut self, linked_worktrees: Option<linked_worktree::Project>) {
        self.linked_worktrees = linked_worktrees;
    }

    /// Open these folders for reading to a main agent's file tools. Take them
    /// from [`project_folders::readable`], which checks them for this policy.
    pub fn set_project_folders(&mut self, folders: Vec<PathBuf>) {
        self.project_folders = folders;
    }
    /// Snapshot the route configuration before applying any request-specific restrictions.
    pub fn from_config(config: &Config, storage: &Path, roots: Vec<PathBuf>, home: &Path) -> Self {
        Self::from_config_for_route(config, storage, roots, home, capture_outside_route_policy())
    }

    /// Build a policy using the requesting thread's outside rule, not the
    /// background worker's default.
    pub fn from_config_for_route(
        config: &Config,
        storage: &Path,
        roots: Vec<PathBuf>,
        home: &Path,
        route: OutsideRoutePolicy,
    ) -> Self {
        let mut floor_rules = Vec::new();
        let roots = roots
            .into_iter()
            .map(|root| {
                // The paths compared with these are folded the same way.
                aft_base::path_aliases::fold(crate::path_identity::normalize_path(&root))
            })
            .collect::<Vec<_>>();
        let mut resolved = crate::policy_path::PolicyPaths::default();
        let logins = LoginFloor::load(home, &roots, &mut resolved, &config.bash.env);
        let shell_write_floor = closed_to_escapes(home, |key| std::env::var_os(key))
            .map(|path| {
                let path = resolved.resolve(&path);
                floor_rules.push(PolicyFloor {
                    path: path.clone(),
                    rule: FloorRule::CredentialPath,
                });
                path
            })
            .collect::<Vec<_>>();
        #[cfg(target_os = "linux")]
        let shell_write_floor = shell_write_floor
            .into_iter()
            .chain(
                [
                    PathBuf::from("/run/user"),
                    PathBuf::from("/run/credentials"),
                    PathBuf::from("/run/secrets"),
                ]
                .into_iter()
                .map(|path| {
                    let path = resolved.resolve(&path);
                    floor_rules.push(PolicyFloor {
                        path: path.clone(),
                        rule: FloorRule::CredentialPath,
                    });
                    path
                }),
            )
            .collect::<Vec<_>>();
        let mut absolute_floor = shell_write_floor.clone();
        absolute_floor.extend(config.sandbox.read_deny.iter().map(|path| {
            let path = resolved.resolve(&expand_home(path, home));
            floor_rules.push(PolicyFloor {
                path: path.clone(),
                rule: FloorRule::ConfiguredReadDeny,
            });
            path
        }));
        let mut deny: Vec<_> = [
            (
                home.join(cortexkit_data::HOME_DATA_DIR),
                FloorRule::CortexkitModuleData,
            ),
            (
                home.join(".local/state/cortexkit"),
                FloorRule::CortexkitModuleState,
            ),
            (storage.to_path_buf(), FloorRule::AftStorage),
            (
                home.join(".local/share/cortexkit/run/subc-connection.json"),
                FloorRule::SubcConnection,
            ),
        ]
        .into_iter()
        .map(|(path, rule)| {
            let path = resolved.resolve(&path);
            floor_rules.push(PolicyFloor {
                path: path.clone(),
                rule,
            });
            path
        })
        .collect();
        if config.cache_dir.is_some() {
            let path = resolved.resolve(&crate::cache_location::cache_root(config));
            floor_rules.push(PolicyFloor {
                path: path.clone(),
                rule: FloorRule::AftStorage,
            });
            deny.push(path);
        }
        if let Some(path) = &config.semantic.subc_connection_file {
            let path = expand_home(path, home);
            let path = resolved.resolve(&if path.is_absolute() {
                path
            } else {
                home.join(path)
            });
            floor_rules.push(PolicyFloor {
                path: path.clone(),
                rule: FloorRule::SubcConnection,
            });
            deny.push(path);
        }
        for floor in environment_private_store_floors(|key| std::env::var_os(key)) {
            deny.push(floor.path.clone());
            floor_rules.push(floor);
        }
        // Path floors cannot see a hard link to a protected file from an
        // allowed folder; the content openers compare opened files with the
        // small credential floors registered here.
        aft_base::opened_floor::register(
            floor_rules
                .iter()
                .filter(|floor| {
                    matches!(
                        floor.rule,
                        FloorRule::CredentialPath
                            | FloorRule::ConfiguredReadDeny
                            | FloorRule::SubcConnection
                    )
                })
                .map(|floor| floor.path.clone())
                .chain(logins.files()),
            floor_rules
                .iter()
                .filter(|floor| matches!(floor.rule, FloorRule::CortexkitModuleData))
                .map(|floor| floor.path.clone()),
        );
        let private_store_carveouts = cortexkit_data::data_roots(home)
            .into_iter()
            .map(|data| resolved.resolve(&data.join(cortexkit_data::WORKTREES)))
            .collect();
        // The roots hold the session's project alone, already resolved.
        let own_workspace = roots.first().and_then(|resolved| {
            let configured = config.project_root.as_deref().unwrap_or(resolved);
            AgentWorkspace::of_project(configured, || resolved.clone(), home)
        });
        let mut read_allow = roots.clone();
        let managed_paths = environment::managed_read_paths(config, storage);
        read_allow.extend(
            managed_paths
                .into_iter()
                .filter(|path| path.exists())
                .map(|path| resolved.resolve(&path)),
        );
        Self {
            personal_pi_outside: matches!(route.0, PersonalOutside::Pi { .. }),
            standalone_temp_roots: Vec::new(),
            standalone_temp_guard_roots: Vec::new(),
            standalone_managed_temp_roots: Vec::new(),
            standalone_owned_scratch: false,
            head_temp: false,
            delete_checks_open_files: false,
            standalone_main_roots: Vec::new(),
            linked_worktrees: None,
            project_folders: Vec::new(),
            mode: ApprovalMode::Ask,
            private_stores: SandboxDataPolicy {
                deny,
                read_allow,
                read_files: Vec::new(),
                write_allow: roots.clone(),
                read_metadata_allow: Vec::new(),
                session_task_read_dir: None,
            },
            roots,
            outside: OutsideRoots::for_route(config, route).decision(config.project_root.is_some()),
            allow_outside_file_reads: false,
            allow_personal_file_reads: matches!(route.0, PersonalOutside::Pi { read_only: true })
                && config.file_access.outside_project == OutsideProject::AskToChange,
            absolute_floor,
            logins,
            floor_rules,
            close_cortexkit_data: config.sandbox.close_cortexkit_data,
            shell_write_floor,
            grants: Vec::new(),
            library_read_grants: Vec::new(),
            worker: false,
            protects_project_controls: false,
            scope_grants_denial: scope_grants_denial(),
            shell_write_allow: config
                .sandbox
                .write_allow
                .iter()
                .map(|path| expand_home(path, home))
                .collect(),
            private_store_carveouts,
            own_workspace,
            saved_outputs: cortexkit_data::saved_output_roots(home)
                .iter()
                .map(|root| resolved.resolve(root))
                .collect(),
        }
    }

    /// Installs saved scope grants and, separately, the built-in Rust library
    /// read policy when the scope is a live worker or a main agent. Every
    /// scoped policy comes through here, so the in-process tool checks and the
    /// subc consent and launch checks cannot disagree about what an agent may
    /// read.
    pub fn install_scope_grants(
        &mut self,
        stored: Vec<AccessGrant>,
        role: crate::db::access_grants::ScopeRole,
    ) {
        self.install_scope_grants_from(stored, role, WorkerRustSources::daemon());
    }

    /// Apply the limits of a worker. They don't depend on its database row,
    /// which only decides about saved permissions and library reads.
    pub fn limit_to_worker(&mut self) {
        self.worker = true;
        self.set_outside(worker_outside(self.outside.clone()));
    }

    /// Install the read allowance for a call running as a verified main agent.
    pub fn allow_head_file_reads(&mut self) {
        self.allow_outside_file_reads = !self.worker && self.scope_grants_denial.is_none();
    }

    /// Override outside access for all operations, including any read allowance.
    pub fn set_outside(&mut self, decision: AccessDecision) {
        self.outside = decision;
        self.allow_outside_file_reads = false;
        self.allow_personal_file_reads = false;
    }

    pub fn outside_for_file_operation(&self, operation: AccessOperation) -> AccessDecision {
        if operation == AccessOperation::Read
            && (self.allow_outside_file_reads || self.allow_personal_file_reads)
            && self.outside == AccessDecision::Ask
        {
            AccessDecision::Allow
        } else {
            self.outside.clone()
        }
    }

    /// The outside rule for call-wide checks such as opening network shares.
    /// Only a personal file call known to be read-only can use the read rule
    /// before a particular file operation is known.
    pub fn outside_for_file_call(&self) -> AccessDecision {
        if self.allow_personal_file_reads {
            self.outside_for_file_operation(AccessOperation::Read)
        } else {
            self.outside.clone()
        }
    }

    fn install_scope_grants_from(
        &mut self,
        stored: Vec<AccessGrant>,
        role: crate::db::access_grants::ScopeRole,
        rust_sources: &WorkerRustSources,
    ) {
        use crate::db::access_grants::ScopeRole;
        if role == ScopeRole::Worker {
            self.limit_to_worker();
        }
        self.scope_grants_denial = self.scope_grants_denial.or(scope_grants_denial());
        let reads_libraries = match role {
            ScopeRole::Worker => true,
            // `refuse` keeps a main agent inside its project, and a flow gets
            // nothing from its head but the project.
            ScopeRole::Head => {
                !matches!(self.outside, AccessDecision::Deny(_))
                    && self.scope_grants_denial.is_none()
            }
            ScopeRole::Other => false,
        };
        self.library_read_grants = if reads_libraries {
            rust_sources.grants()
        } else {
            Vec::new()
        };
        // Policies captured by a handler's off-thread work must also carry no
        // agent grants; a thread-local decision check alone would not do that.
        if self.scope_grants_denial.is_some() {
            self.grants.clear();
            return;
        }
        self.grants = stored;
    }

    /// Let a main agent's file tools use the temporary folder without a
    /// question, under the guards of the plugins' temp allowance: no database,
    /// no hard link or special file, and no scratch folder of another session.
    pub fn allow_head_temp(&mut self, overridden: Option<&[PathBuf]>) {
        self.head_temp = true;
        self.standalone_temp_roots = temp::head_roots(overridden);
        self.standalone_temp_guard_roots = self.standalone_temp_roots.clone();
        self.standalone_managed_temp_roots = temp::managed_roots();
    }

    /// Whether a main agent must open the very file the temp guards checked.
    /// A permission to read the whole shared folder still requires that check.
    pub fn reads_through_head_temp(&self, path: &Path) -> bool {
        self.head_temp
            && !self.allow_outside_file_reads
            && self
                .standalone_temp_roots
                .iter()
                .any(|root| path.starts_with(root))
            && !self.admitted_without_temp(
                AccessOperation::Read,
                path,
                false,
                self.linked_worktrees.as_ref(),
                false,
            )
    }

    /// Return the worker's configured checkout and the checkout entry named by
    /// an outside path, without following links below the checkouts base.
    /// The path must be absolute and normalized.
    pub fn outside_worker_checkout(&self, path: &Path) -> Option<(&Path, PathBuf)> {
        if !self.worker || !path.is_absolute() {
            return None;
        }
        let checkout = self.roots.first()?.as_path();
        if !checkout.is_absolute() {
            return None;
        }
        let (own_base, own_relative) =
            worker_checkout_location(checkout, &self.private_store_carveouts)?;
        // Use the worker's checkout depth instead of assuming a folder name
        // or a fixed number of grouping directories under worktrees.
        let depth = own_relative.components().count();
        if depth == 0 {
            return None;
        }
        let (base, relative) = worker_checkout_location(path, &self.private_store_carveouts)?;
        if base == own_base && relative.starts_with(&own_relative) {
            return None;
        }
        let requested_depth = relative.components().count();
        let requested_checkout = relative
            .ancestors()
            .nth(requested_depth.checked_sub(depth)?)?;
        Some((checkout, base.join(requested_checkout)))
    }

    pub fn decide(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
    ) -> AccessDecision {
        self.decide_inner(
            operation,
            path,
            owned_artifact,
            PathCheck::Unresolved,
            self.linked_worktrees.as_ref(),
            FloorView::FileTools,
        )
    }

    pub fn decide_resolved(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
    ) -> AccessDecision {
        self.decide_inner(
            operation,
            path,
            owned_artifact,
            PathCheck::Resolved,
            self.linked_worktrees.as_ref(),
            FloorView::FileTools,
        )
    }

    /// Judge a resolved directory entry for enumeration, not for opening it.
    #[doc(hidden)]
    pub fn decide_walk_entry(
        &self,
        path: &Path,
        sidecars: &aft_base::live_db_files::WalkSidecarRefresh,
    ) -> AccessDecision {
        self.decide_inner(
            AccessOperation::Read,
            path,
            false,
            PathCheck::Walk(sidecars),
            self.linked_worktrees.as_ref(),
            FloorView::FileTools,
        )
    }

    /// The decision for a target of a shell command, at its resolved location.
    /// Unlike a file tool's path, it can be a login that the command's sandbox
    /// closes or the person opens for one command.
    pub fn decide_command_target(&self, operation: AccessOperation, path: &Path) -> AccessDecision {
        self.decide_inner(
            operation,
            path,
            false,
            PathCheck::Resolved,
            self.linked_worktrees.as_ref(),
            FloorView::Capability,
        )
    }

    /// Check a link entry itself after resolving its parent directory. Scope
    /// and ownership are decided at the target, but neither a grant nor an
    /// allowed target lets a read reach into a protected directory for a link.
    pub fn read_link_location_is_blocked(&self, location: &Path) -> bool {
        self.floor_for_path_using(
            AccessOperation::Read,
            location,
            false,
            PathCheck::Resolved,
            FloorView::FileTools,
        )
        .is_some()
    }

    /// The read decision for `path`, a resolved location, judged by its name
    /// alone: the same as [`decide_resolved`](Self::decide_resolved) for a
    /// read that names no owned artifact, except that nothing is read from
    /// disk. A saved grant and `file_access.outside_project: "allow"` both
    /// answer here, for a file that the call found by itself as for one that it
    /// named: `allow` opens every folder that a saved grant could open, under
    /// the same floors. A one-time approval doesn't answer here. It belongs to
    /// one call, not to this policy, so the caller gets `Ask`.
    /// It does not ask whether the file is a live database by its file
    /// identity, so the caller must check registered database names and files
    /// with more than one name itself. `None` when the decision needs the
    /// file itself (a file under a guarded temp folder).
    pub fn decide_read_by_path(&self, path: &Path) -> Option<AccessDecision> {
        let (decision, needs_file) =
            by_path_alone(|| self.decide_resolved(AccessOperation::Read, path, false));
        (!needs_file).then_some(decision)
    }

    /// Let this thread touch only the network shares that this policy allows
    /// without a question, for a check that runs outside a tool call. `None`
    /// on a system without such paths.
    #[doc(hidden)]
    #[must_use]
    pub fn allow_network_shares(&self) -> Option<crate::read_fence::NetworkShareGuard> {
        use aft_base::network_share::{rule_applies, Allowance};

        rule_applies().then(|| {
            let everywhere = self.mode == ApprovalMode::FullAccess
                || (self.outside == AccessDecision::Allow && self.scope_grants_denial.is_none());
            let folders = self.roots.iter().cloned();
            let folders = folders.chain(self.grants.iter().map(|grant| grant.path.clone()));
            let home = std::iter::once(aft_base::read_deny::home_folder());
            crate::read_fence::allow_network_shares(
                Allowance::with_current(folders.chain(home)).everywhere(everywhere),
            )
        })
    }

    /// The decision for `path`, a network folder that nothing may look at
    /// yet, judged by its text alone. The usual checks follow once it may.
    pub fn decide_by_text(&self, operation: AccessOperation, path: &Path) -> AccessDecision {
        by_path_alone(|| {
            self.decide_inner(
                operation,
                path,
                false,
                PathCheck::NetworkShare,
                None,
                FloorView::FileTools,
            )
        })
        .0
    }

    fn decide_inner(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
        check: PathCheck<'_>,
        linked_worktrees: Option<&linked_worktree::Project>,
        view: FloorView,
    ) -> AccessDecision {
        let floor = self.floor_for_path_using(operation, path, owned_artifact, check, view);
        if floor.is_some() {
            return AccessDecision::Deny(AccessDenial::Floor);
        }
        // A plugin's guards come first, whatever else opens the path.
        let delegated = matches!(check, PathCheck::DelegatedCapability);
        let file_operation = matches!(view, FloorView::FileTools)
            && !matches!(
                check,
                PathCheck::DelegatedCapability | PathCheck::NetworkShare
            );
        let head_read =
            file_operation && operation == AccessOperation::Read && self.allow_outside_file_reads;
        let admitted = self.admitted_without_temp(
            operation,
            path,
            owned_artifact,
            linked_worktrees,
            delegated,
        );
        if !self.standalone_temp_guard_roots.is_empty() && !(self.head_temp && admitted) {
            let managed = self
                .standalone_managed_temp_roots
                .iter()
                .any(|root| path.starts_with(root))
                || crate::task_temp_reads::is_scratch(path);
            if managed && !self.standalone_owned_scratch {
                return AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                    path,
                    temp::TempReason::OtherSessionScratch,
                )));
            }
            // Ordinary reads don't need the temporary-folder exception when
            // allowed outside the project. Other sessions' scratch stays closed.
            if !(self.head_temp && head_read)
                && self
                    .standalone_temp_guard_roots
                    .iter()
                    .any(|root| path.starts_with(root))
            {
                // The root itself isn't refused here: a search or a replacement
                // names it and leaves out the files that these guards close.
                // `decide_tree_write` keeps it from being deleted or moved.
                if PATH_ONLY.with(std::cell::Cell::get) != PathOnly::Off {
                    // Judging this file needs its type and link count.
                    PATH_ONLY.with(|state| state.set(PathOnly::NeedsFile));
                    return AccessDecision::Deny(AccessDenial::Floor);
                }
                let admit_sqlite = self.delete_checks_open_files;
                let checked = crate::bounded_io::run(path, None, move |path| {
                    Ok(temp::safe_file(&path, admit_sqlite))
                })
                .unwrap_or_else(|_| Err(temp::TempDenial::new(path, temp::TempReason::Unreadable)));
                if let Err(denial) = checked {
                    return AccessDecision::Deny(AccessDenial::UnsafeTemp(denial));
                }
            }
        }
        let inside = self.roots.iter().any(|root| path.starts_with(root));
        if self.mode == ApprovalMode::ReadOnly && operation == AccessOperation::Write && !inside {
            return AccessDecision::Deny(AccessDenial::ReadOnly);
        }
        let scope_denial = self.scope_grants_denial.or_else(scope_grants_denial);
        if admitted
            || self.standalone_owned_scratch
            || (self.outside_may_ask()
                // A main agent can't hand the temporary folder to a worker.
                && !(self.head_temp && delegated)
                && self.temp_admits(operation, path, view))
        {
            AccessDecision::Allow
        } else if matches!(view, FloorView::FileTools)
            && operation == AccessOperation::Write
            && self.head_shared_temp_grant_covers(operation, path)
        {
            // A whole-folder approval never opens writes to another account's
            // entries, including a retry carrying a call-bound approval.
            AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                path,
                temp::TempReason::OtherAccount,
            )))
        } else {
            // An outside allowance isn't a capability to pass to a worker.
            // A program acting for a verified head can use its read allowance
            // even if the program cannot ask the person for permission.
            let outside = if file_operation {
                self.outside_for_file_operation(operation)
            } else {
                self.outside.clone()
            };
            let outside = if outside == AccessDecision::Allow
                && (delegated
                    || (scope_denial.is_some() && !self.personal_pi_outside)
                    || route_requires_ask_refusal(head_read))
            {
                AccessDecision::Ask
            } else {
                outside
            };
            match (self.mode, outside, scope_denial) {
                (ApprovalMode::FullAccess, AccessDecision::Ask, _) => AccessDecision::Allow,
                (_, AccessDecision::Deny(AccessDenial::OutsideRoots), Some(reason)) => {
                    AccessDecision::Deny(AccessDenial::ScopeGrants(reason))
                }
                (_, outside, _) => outside,
            }
        }
    }

    fn outside_may_ask(&self) -> bool {
        matches!(self.outside, AccessDecision::Ask | AccessDecision::Allow)
    }

    fn temp_admits(&self, operation: AccessOperation, path: &Path, view: FloorView) -> bool {
        self.standalone_temp_roots
            .iter()
            .any(|root| path.starts_with(root))
            && (!self.head_temp
                || (operation == AccessOperation::Read
                    && matches!(view, FloorView::FileTools)
                    && self.head_shared_temp_grant_covers(operation, path))
                || temp::entry_is_own(path, &self.standalone_temp_roots))
    }

    fn head_shared_temp_grant_covers(&self, operation: AccessOperation, path: &Path) -> bool {
        self.head_temp
            && self
                .scope_grants_denial
                .or_else(scope_grants_denial)
                .is_none()
            && self
                .grants
                .iter()
                .any(|grant| temp::is_shared_subtree(grant) && grant.covers(operation, path))
    }

    /// Whether a rule other than the temporary folder's opens `path` without a
    /// question.
    fn admitted_without_temp(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
        linked_worktrees: Option<&linked_worktree::Project>,
        delegated: bool,
    ) -> bool {
        let exceptions = match operation {
            AccessOperation::Read => &self.private_stores.read_allow,
            AccessOperation::Write => &self.private_stores.write_allow,
        };
        let scope_denial = self.scope_grants_denial.or_else(scope_grants_denial);
        self.roots.iter().any(|root| path.starts_with(root))
            // A linked worktree's verified main checkout is readable without an
            // ask, but it is not one of the route's roots: writes there ask like
            // any other write outside every root.
            || (operation == AccessOperation::Read
                && self
                    .standalone_main_roots
                    .iter()
                    .any(|root| path.starts_with(root)))
            || exceptions.iter().any(|root| path.starts_with(root))
            || (operation == AccessOperation::Read && owned_artifact)
            || self
                .library_read_grants
                .iter()
                .any(|grant| grant.covers(operation, path))
            || (scope_denial.is_none()
                && self
                    .grants
                    .iter()
                    .any(|grant| {
                        !temp::is_shared_subtree(grant) && grant.covers(operation, path)
                    }))
            // Neither a worker nor a shell command gets a folder by this rule.
            || (operation == AccessOperation::Read
                && !delegated
                && scope_denial.is_none()
                && self.outside_may_ask()
                && self
                    .project_folders
                    .iter()
                    .any(|folder| path.starts_with(folder)))
            || (operation == AccessOperation::Read
                && self.outside_may_ask()
                && self.mode != ApprovalMode::FullAccess
                && linked_worktrees.is_some_and(|project| project.admits(path)))
    }

    fn describe_floor(&self, path: &Path) -> PolicyFloor {
        self.floor_rules
            .iter()
            .find(|floor| floor.path == path)
            .cloned()
            .unwrap_or_else(|| PolicyFloor {
                path: path.to_path_buf(),
                // Public floor vectors also accept programmatically supplied denies.
                rule: FloorRule::PolicyFloor,
            })
    }

    pub fn floor_denial_message(
        &self,
        operation: AccessOperation,
        identity: &Path,
        original: &Path,
        owned_artifact: bool,
    ) -> String {
        if let Some(mut floor) = self.floor_for_path(operation, identity, owned_artifact) {
            // A connection credential can sit below the broader module-data floor.
            if matches!(
                floor.rule,
                FloorRule::CortexkitModuleData | FloorRule::CortexkitModuleState
            ) && self.floor_rules.iter().any(|candidate| {
                matches!(candidate.rule, FloorRule::SubcConnection)
                    && floor_contains(identity, &candidate.path)
            }) {
                floor.rule = FloorRule::SubcConnection;
            }
            if let Some(message) = self.cortexkit_file_denial_message(&floor, identity, original) {
                return message;
            }
            match floor.rule {
                FloorRule::CredentialPath if self.logins.is_personal_login(&floor.path) => {
                    let path = original.display();
                    return format!("'{path}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.");
                }
                FloorRule::AftStorage => return aft_storage_denial_message(original.display()),
                FloorRule::CortexkitModuleState => {
                    // The state-folder name comes from the resolved path, even through an alias.
                    if let Some(std::path::Component::Normal(module)) =
                        identity.components().nth(floor.path.components().count())
                    {
                        let module = module.to_string_lossy();
                        let path = original.display();
                        return format!("path '{path}' is in the {module} module's state folder. AFT's file tools never open it. Use the {module} module's own commands, or ask the agent that owns it.");
                    }
                }
                _ => {}
            }
        }
        format!(
            "path '{}' is denied by the access policy floor",
            original.display()
        )
    }

    #[cfg(unix)]
    pub fn add_session_store_floor(&mut self, path: PathBuf) {
        self.floor_rules.push(PolicyFloor {
            path: path.clone(),
            rule: FloorRule::SessionStore,
        });
        self.private_stores.deny.push(path);
    }

    fn floor_for_path(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
    ) -> Option<PolicyFloor> {
        self.floor_for_path_using(
            operation,
            path,
            owned_artifact,
            PathCheck::Unresolved,
            FloorView::FileTools,
        )
    }

    fn floor_for_path_using(
        &self,
        operation: AccessOperation,
        path: &Path,
        owned_artifact: bool,
        check: PathCheck<'_>,
        view: FloorView,
    ) -> Option<PolicyFloor> {
        let resolved = matches!(
            check,
            PathCheck::Resolved | PathCheck::NetworkShare | PathCheck::Walk(_)
        );
        let contains = if resolved {
            floor_contains_resolved
        } else {
            floor_contains
        };
        if crate::task_temp_reads::is_task_environment(path) {
            return Some(PolicyFloor {
                path: path.to_path_buf(),
                rule: FloorRule::TaskEnvironment,
            });
        }
        if let Some(floor) = self
            .absolute_floor
            .iter()
            .find(|floor| contains(path, floor))
        {
            return Some(self.describe_floor(floor));
        }
        if view == FloorView::FileTools {
            let location = if resolved {
                Cow::Borrowed(path)
            } else {
                floor_location(path)
            };
            if let Some(login) = self.logins.holding(&location) {
                return Some(login_floor(login));
            }
        }
        // Not even a project or a grant above the folder opens it.
        if !(operation == AccessOperation::Read && owned_artifact) {
            if let Some(floor) = self.saved_outputs_floor(path, contains) {
                return Some(floor);
            }
        }
        // Project roots and capability grants cannot admit AFT's SQLite files:
        // closing a second descriptor releases the process's SQLite locks.
        // Ownership-checked task output keeps its separate, non-SQLite read path.
        if !(operation == AccessOperation::Read && owned_artifact) {
            if let Some(floor) = self.floor_rules.iter().find(|floor| {
                matches!(floor.rule, FloorRule::AftStorage) && contains(path, &floor.path)
            }) {
                return Some(floor.clone());
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        aft_base::policy_path::path_probe::record(
            aft_base::policy_path::path_probe::Kind::SqliteFloor,
            path,
        );
        if PATH_ONLY.with(std::cell::Cell::get) == PathOnly::Off
            && match check {
                PathCheck::Walk(sidecars) => sidecars.is_live_file(path),
                _ => crate::db::file_identity::is_live_sqlite_file(path),
            }
        {
            return Some(PolicyFloor {
                path: path.to_path_buf(),
                rule: FloorRule::AftStorage,
            });
        }
        let project_code = self.is_project_code(path);
        if view != FloorView::Shell && !project_code {
            if !(operation == AccessOperation::Read && owned_artifact) {
                if let Some(floor) = self.closed_cortexkit_data_floor(path, contains) {
                    return Some(floor);
                }
            }
            if let Some(floor) = self.cortexkit_file_floor(operation, path) {
                return Some(floor);
            }
        }
        let exceptions = match operation {
            AccessOperation::Read => &self.private_stores.read_allow,
            AccessOperation::Write => &self.private_stores.write_allow,
        };
        if !exceptions.iter().any(|root| path.starts_with(root))
            && !(operation == AccessOperation::Read && owned_artifact)
            && !project_code
        {
            return self.private_stores.deny.iter().find_map(|floor| {
                if !contains(path, floor) {
                    return None;
                }
                let matched = self.describe_floor(floor);
                // File tools check the narrower data-folder floor above. For
                // shells, keep the staging prefix unresolved so a staging
                // symlink cannot exempt its target from the broad floor.
                if matches!(matched.rule, FloorRule::CortexkitModuleData)
                    && (view != FloorView::Shell || path.starts_with(&floor.join("staging")))
                {
                    return self
                        .floor_rules
                        .iter()
                        .find(|other| {
                            other.path == *floor
                                && !matches!(other.rule, FloorRule::CortexkitModuleData)
                        })
                        .cloned();
                }
                Some(matched)
            });
        }
        None
    }

    /// Whether `path`, a resolved location in a private store, holds project
    /// code: a worker's checkout, or this session's own agent workspace.
    fn is_project_code(&self, path: &Path) -> bool {
        self.private_store_carveouts
            .iter()
            .any(|carveout| path.starts_with(carveout))
            || self
                .own_workspace
                .as_ref()
                .is_some_and(|own| own.holds(path))
    }

    /// The resolved working folder of the agent whose project this session
    /// works in, when that agent has no project folder of its own.
    pub fn own_workspace(&self) -> Option<&Path> {
        self.own_workspace.as_ref().map(AgentWorkspace::folder)
    }

    /// Check an entry in the delete manifest by location, without following its final link.
    pub fn cortexkit_tree_entry_denial(&self, path: &Path) -> Option<String> {
        if self.is_project_code(path) {
            return None;
        }
        let floor = self
            .saved_outputs_floor(path, floor_contains_resolved)
            .or_else(|| self.closed_cortexkit_data_floor(path, floor_contains_resolved))
            .or_else(|| self.cortexkit_file_floor(AccessOperation::Write, path))?;
        self.cortexkit_file_denial_message(&floor, path, path)
    }

    /// The folders of saved tool outputs that this policy closes.
    pub fn saved_outputs(&self) -> &[PathBuf] {
        &self.saved_outputs
    }

    fn saved_outputs_floor(
        &self,
        path: &Path,
        contains: fn(&Path, &Path) -> bool,
    ) -> Option<PolicyFloor> {
        self.saved_outputs
            .iter()
            .find(|root| contains(path, root))
            .map(|root| PolicyFloor {
                path: root.clone(),
                rule: FloorRule::SavedOutputs,
            })
    }

    fn closed_cortexkit_data_floor(
        &self,
        path: &Path,
        contains: fn(&Path, &Path) -> bool,
    ) -> Option<PolicyFloor> {
        if !self.close_cortexkit_data {
            return None;
        }
        self.floor_rules
            .iter()
            .find(|floor| {
                floor.rule == FloorRule::CortexkitModuleData
                    && cortexkit_data::closed_within(&floor.path, path, contains)
            })
            .cloned()
    }

    fn cortexkit_file_denial_message(
        &self,
        floor: &PolicyFloor,
        identity: &Path,
        original: &Path,
    ) -> Option<String> {
        if self.close_cortexkit_data && floor.rule == FloorRule::CortexkitModuleData {
            return Some(cortexkit_data::closed_denial_message(
                &floor.path,
                identity,
                original,
            ));
        }
        cortexkit_data_denial_message(floor.rule, original)
    }

    fn cortexkit_file_floor(&self, operation: AccessOperation, path: &Path) -> Option<PolicyFloor> {
        self.floor_rules
            .iter()
            .filter(|floor| matches!(floor.rule, FloorRule::CortexkitModuleData))
            .find_map(|floor| {
                let (path, rule) = match cortexkit_data::floor(
                    &floor.path,
                    path,
                    operation == AccessOperation::Write,
                )? {
                    DataFloor::Closed(folder) => {
                        (floor.path.join(folder), FloorRule::CortexkitModuleData)
                    }
                    DataFloor::ReadOnly(folder) => {
                        (floor.path.join(folder), FloorRule::CortexkitBusDataWrite)
                    }
                    DataFloor::Database => (path.to_path_buf(), FloorRule::CortexkitDatabase),
                    DataFloor::Credential => (path.to_path_buf(), FloorRule::CortexkitCredential),
                };
                Some(PolicyFloor { path, rule })
            })
    }

    /// Report the same floor that rejects a capability, including a protected
    /// descendant of a subtree. Provenance is recorded when the floor is built.
    pub fn capability_floor(
        &self,
        operation: AccessOperation,
        kind: GrantKind,
        path: &Path,
    ) -> Option<PolicyFloor> {
        self.capability_floor_using(operation, kind, path, FloorView::Capability)
    }

    /// The floor that keeps file tools away from the file at `path`, for a
    /// tool that opens it before the other access checks.
    pub fn file_floor(&self, operation: AccessOperation, path: &Path) -> Option<PolicyFloor> {
        self.floor_for_path(operation, path, false)
    }

    fn capability_floor_using(
        &self,
        operation: AccessOperation,
        kind: GrantKind,
        path: &Path,
        view: FloorView,
    ) -> Option<PolicyFloor> {
        if kind == GrantKind::Subtree {
            if view == FloorView::FileTools {
                if let Some(login) = self.logins.below(&floor_location(path)) {
                    return Some(login_floor(login));
                }
            }
            for floor in self
                .absolute_floor
                .iter()
                .chain(&self.private_stores.deny)
                .chain(&self.saved_outputs)
            {
                if floor_contains(floor, path) {
                    if let Some(matched) = self.floor_for_path_using(
                        operation,
                        floor,
                        false,
                        PathCheck::Unresolved,
                        view,
                    ) {
                        return Some(matched);
                    }
                }
            }
        }
        self.floor_for_path_using(operation, path, false, PathCheck::Unresolved, view)
    }

    /// A tree replacement/unlink must not indirectly remove a denied descendant.
    /// Exact location checks still preserve final symlinks instead of following them.
    pub fn decide_tree_write(&self, path: &Path) -> AccessDecision {
        self.decide_tree_write_using(path, FloorView::FileTools)
    }

    /// Close the files that Git, editors and shells run later to this
    /// policy's writes, if `mode` is one that protects them.
    pub fn set_project_control_mode(&mut self, mode: Option<crate::config::SandboxMode>) {
        self.protects_project_controls = mode.is_some_and(project_controls::enabled);
    }

    /// Check a file tool's spelling as well as the resolved identity it will
    /// touch. The protection of project controls never participates in shell grant admission.
    pub fn decide_file_write(&self, spelled: &Path, identity: &Path, tree: bool) -> AccessDecision {
        self.decide_file_write_using(spelled, identity, tree, FloorView::FileTools)
    }

    /// [`Self::decide_file_write`] for a folder that a command may change.
    pub fn decide_command_tree_write(&self, spelled: &Path, identity: &Path) -> AccessDecision {
        self.decide_file_write_using(spelled, identity, true, FloorView::Capability)
    }

    fn decide_file_write_using(
        &self,
        spelled: &Path,
        identity: &Path,
        tree: bool,
        view: FloorView,
    ) -> AccessDecision {
        let decision = if tree {
            self.decide_tree_write_using(identity, view)
        } else {
            self.decide(AccessOperation::Write, identity, false)
        };
        if self.protects_project_controls && !matches!(decision, AccessDecision::Deny(_)) {
            let grants = self.grants.iter().filter(|grant| {
                grant.operation == AccessOperation::Write && grant.kind == GrantKind::Subtree
            });
            let roots = self
                .roots
                .iter()
                .chain(grants.map(|grant| &grant.path))
                .map(PathBuf::as_path)
                .collect::<Vec<_>>();
            let exact_file_grant = self.grants.iter().any(|grant| {
                grant.kind == GrantKind::File && grant.covers(AccessOperation::Write, identity)
            });
            match project_controls::protects_write(
                &roots,
                exact_file_grant,
                spelled,
                identity,
                tree,
            ) {
                Ok(true) => return AccessDecision::Deny(AccessDenial::ProjectControl),
                Err(project_controls::Unverified::TooLarge(folder)) => {
                    return AccessDecision::Deny(AccessDenial::ProjectControlTooLarge(folder))
                }
                Err(project_controls::Unverified::Io(error)) => {
                    return AccessDecision::Deny(AccessDenial::ProjectControlUnverified(
                        error.kind(),
                        error.raw_os_error(),
                    ))
                }
                Ok(false) => {}
            }
        }
        decision
    }

    pub fn decide_shell_tree_write(&self, path: &Path) -> AccessDecision {
        self.decide_tree_write_using(path, FloorView::Shell)
    }

    fn decide_tree_write_using(&self, path: &Path, view: FloorView) -> AccessDecision {
        if self
            .capability_floor_using(AccessOperation::Write, GrantKind::Subtree, path, view)
            .is_some()
        {
            return AccessDecision::Deny(AccessDenial::Floor);
        }
        if !self.standalone_temp_guard_roots.is_empty()
            && !(self.head_temp
                && self.admitted_without_temp(
                    AccessOperation::Write,
                    path,
                    false,
                    self.linked_worktrees.as_ref(),
                    false,
                ))
        {
            if self
                .standalone_temp_guard_roots
                .iter()
                .chain(&self.standalone_temp_roots)
                .any(|root| path == root)
            {
                return AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                    path,
                    temp::TempReason::ProtectedRoot,
                )));
            }
            if !self.standalone_owned_scratch {
                if let Some(root) = self
                    .standalone_managed_temp_roots
                    .iter()
                    .find(|root| root.starts_with(path))
                {
                    return AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                        root,
                        temp::TempReason::OtherSessionScratch,
                    )));
                }
            }
            if self
                .standalone_temp_guard_roots
                .iter()
                .any(|root| path.starts_with(root))
            {
                let managed = self.standalone_managed_temp_roots.clone();
                let owned = self.standalone_owned_scratch;
                let admit_sqlite = self.delete_checks_open_files;
                let checked = crate::bounded_io::run(path, None, move |path| {
                    Ok(temp::safe_tree(&path, &managed, owned, admit_sqlite))
                })
                .unwrap_or_else(|_| Err(temp::TempDenial::new(path, temp::TempReason::Unreadable)));
                if let Err(denial) = checked {
                    return AccessDecision::Deny(AccessDenial::UnsafeTemp(denial));
                }
            }
        }
        self.decide_inner(
            AccessOperation::Write,
            path,
            false,
            PathCheck::Unresolved,
            self.linked_worktrees.as_ref(),
            view,
        )
    }

    /// A subtree capability includes future descendants, not just the paths that
    /// exist today. A file grant cannot cover it, and any denied descendant wins.
    /// Linked checkout reads do not contribute shell or delegated capabilities.
    pub fn decide_capability(
        &self,
        operation: AccessOperation,
        kind: GrantKind,
        path: &Path,
    ) -> AccessDecision {
        self.decide_capability_using(operation, kind, path, FloorView::Capability)
    }

    /// True only when a saved grant covers the request and policy still allows it.
    pub fn saved_grant_covers(
        &self,
        operation: AccessOperation,
        kind: GrantKind,
        path: &Path,
    ) -> bool {
        self.scope_grants_denial
            .or_else(scope_grants_denial)
            .is_none()
            && self
                .grants
                .iter()
                .any(|grant| grant.covers_kind(operation, path, kind))
            && self.decide_capability(operation, kind, path) == AccessDecision::Allow
    }

    fn decide_capability_using(
        &self,
        operation: AccessOperation,
        kind: GrantKind,
        path: &Path,
        view: FloorView,
    ) -> AccessDecision {
        if kind == GrantKind::File {
            return self.decide_inner(
                operation,
                path,
                false,
                PathCheck::DelegatedCapability,
                None,
                view,
            );
        }
        if self
            .capability_floor_using(operation, kind, path, view)
            .is_some()
        {
            return AccessDecision::Deny(AccessDenial::Floor);
        }
        let mut tree_policy = self.clone();
        tree_policy
            .grants
            .retain(|grant| grant.kind == GrantKind::Subtree);
        tree_policy.decide_inner(
            operation,
            path,
            false,
            PathCheck::DelegatedCapability,
            None,
            view,
        )
    }

    pub fn head_policy(&self, grant: &AccessGrant) -> HeadPolicy {
        if self.decide_capability(grant.operation, grant.kind, &grant.path) == AccessDecision::Allow
        {
            HeadPolicy::Allow
        } else {
            HeadPolicy::NotHeld
        }
    }

    /// Select held shell capabilities without widening file grants to directories.
    /// A subtree must be usable in full; a denied descendant cannot be delegated.
    /// The built-in library folders are for a worker's shell. A main agent reads
    /// them with its file tools only.
    pub fn shell_grants(&self, operation: AccessOperation) -> Vec<PathBuf> {
        let libraries = self.library_read_grants.iter().filter(|_| self.worker);
        self.grants
            .iter()
            .chain(libraries)
            .filter(|grant| !temp::is_shared_subtree(grant))
            .filter(|grant| {
                grant.covers(operation, &grant.path)
                    && match operation {
                        AccessOperation::Write => {
                            grant.kind == GrantKind::Subtree
                                && grant.path.is_dir()
                                && self.decide_shell_tree_write(&grant.path)
                                    == AccessDecision::Allow
                        }
                        AccessOperation::Read => {
                            (match grant.kind {
                                GrantKind::Subtree => grant.path.is_dir(),
                                GrantKind::File => grant.path.is_file(),
                            }) && self.decide_capability_using(
                                operation,
                                grant.kind,
                                &grant.path,
                                FloorView::Shell,
                            ) == AccessDecision::Allow
                        }
                    }
            })
            .map(|grant| grant.path.clone())
            .collect()
    }

    /// Compile directory write capabilities and exact read capabilities. An ask
    /// contributes nothing, and a file grant never opens its parent directory.
    pub fn compile_shell(
        &self,
        temp_dir: PathBuf,
        cache_roots: Vec<PathBuf>,
        socket_deny: Vec<PathBuf>,
    ) -> Result<SandboxProfile, SandboxProfileError> {
        let mut writable = self.roots.clone();
        writable.extend(self.shell_write_allow.iter().cloned());
        let write_grants = self.shell_grants(AccessOperation::Write);
        writable.extend(write_grants.iter().cloned());
        let mut profile = SandboxProfile::build(
            writable,
            self.shell_write_floor.clone(),
            Vec::new(),
            Vec::new(),
            self.absolute_floor.clone(),
            socket_deny,
            cache_roots,
            temp_dir.clone(),
        )?;
        profile.data_policy = self.private_stores.clone();
        profile.data_policy.write_allow.extend(write_grants);
        profile
            .data_policy
            .read_allow
            .extend(self.shell_grants(AccessOperation::Read));
        profile.data_policy.read_allow.push(temp_dir.clone());
        profile.data_policy.write_allow.push(temp_dir);
        profile.saved_grants = self.grants.clone();
        Ok(profile)
    }
}

fn login_floor(login: &Path) -> PolicyFloor {
    PolicyFloor {
        path: login.to_path_buf(),
        rule: FloorRule::CredentialPath,
    }
}

fn cortexkit_data_denial_message(rule: FloorRule, path: &Path) -> Option<String> {
    let path = path.display();
    Some(match rule {
        FloorRule::CortexkitModuleData => format!("AFT's file tools never open files in the CortexKit data folder (~/.local/share/cortexkit/), because modules keep live databases there. Ask the owner of the CortexKit daemon about '{path}'."),
        FloorRule::CortexkitBusDataWrite => format!("path '{path}' is in a CortexKit message-bus data folder. AFT's file tools never write there, because the module rewrites these files while it runs."),
        FloorRule::CortexkitDatabase => format!("path '{path}' belongs to a CortexKit database. AFT's file tools never open it, because modules manage their own databases. Use the owning module's own commands."),
        FloorRule::SavedOutputs => format!("path '{path}' is in the folder for saved tool outputs. Only `read`, `grep` and shell commands open a file there, and only for the session it was saved for. Nothing can change it."),
        FloorRule::CortexkitCredential => format!("path '{path}' is a CortexKit credential file. AFT's file tools never open it, because it may contain passwords, tokens or keys."),
        _ => return None,
    })
}

fn environment_private_store_floors(
    getenv: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PolicyFloor> {
    let mut denies = Vec::new();
    for (variable, suffix, absolute_only, rule) in [
        ("SUBC_CONNECTION_FILE", "", false, FloorRule::SubcConnection),
        (
            "XDG_RUNTIME_DIR",
            "subc-connection.json",
            false,
            FloorRule::SubcConnection,
        ),
        (
            "XDG_DATA_HOME",
            "cortexkit",
            true,
            FloorRule::CortexkitModuleData,
        ),
        (
            "XDG_STATE_HOME",
            "cortexkit",
            true,
            FloorRule::CortexkitModuleState,
        ),
    ] {
        let Some(value) = getenv(variable).filter(|value| !value.is_empty()) else {
            continue;
        };
        let mut path = PathBuf::from(value);
        if absolute_only && !path.is_absolute() {
            continue;
        }
        if !suffix.is_empty() {
            path.push(suffix);
        }
        #[cfg(unix)]
        {
            if !path.is_absolute() {
                match std::env::current_dir() {
                    Ok(cwd) => path = cwd.join(path),
                    Err(error) => {
                        log::warn!("skipping sandbox deny from {variable}: {error}");
                        continue;
                    }
                }
            }
            denies.extend(
                crate::sandbox_profile::resolved_env_deny_paths(variable, path)
                    .into_iter()
                    .map(|path| PolicyFloor { path, rule }),
            );
        }
        #[cfg(not(unix))]
        denies.push(PolicyFloor {
            path: policy_path(&path),
            rule,
        });
    }
    denies
}

#[cfg(all(test, unix))]
fn environment_private_store_denies(
    getenv: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    environment_private_store_floors(getenv)
        .into_iter()
        .map(|floor| floor.path)
        .collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn floor_contains(path: &Path, prefix: &Path) -> bool {
    path.starts_with(prefix)
}

/// `path` as [`floor_contains`] compares it with a protected location.
#[cfg(not(windows))]
fn floor_location(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
}

#[cfg(windows)]
fn floor_location(path: &Path) -> Cow<'_, Path> {
    // Resolve short-name aliases and missing descendants through their nearest
    // existing ancestor. Preserve a final symlink's location for unlink checks.
    Cow::Owned(
        if !aft_base::network_share::withheld(path)
            && path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => policy_path(parent).join(name),
                _ => policy_path(path),
            }
        } else {
            policy_path(path)
        },
    )
}

#[cfg(windows)]
pub(crate) fn floor_contains(path: &Path, prefix: &Path) -> bool {
    floor_contains_resolved(&floor_location(path), &policy_path(prefix))
}

pub(crate) use aft_base::policy_path::contains_resolved as floor_contains_resolved;

#[cfg(target_os = "macos")]
pub(crate) use aft_base::policy_path::contains_resolved as floor_contains;

pub use aft_base::read_deny::expand_home;

use crate::policy_path::{permission_reaches, policy_path, same_permission_path};

pub struct StoragePaths;

impl crate::read_policy::StoragePathPolicy for StoragePaths {
    fn identity(&self, path: &Path) -> PathBuf {
        policy_path(path)
    }

    fn contains(&self, path: &Path, prefix: &Path) -> bool {
        floor_contains(path, prefix)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn personal_opencode_consults_rules_only_in_the_allow_setting() {
        use super::*;

        let route = std::sync::Arc::new(());
        let other_routes = [
            AskRoute::Missing,
            AskRoute::Lowered,
            AskRoute::Deny,
            AskRoute::Unavailable,
            AskRoute::Fork {
                tool: "read".into(),
            },
            AskRoute::Plugin {
                scope: plugin::Scope::new(&route, "plugin"),
                once: Vec::new(),
            },
            AskRoute::Consent {
                once: Vec::new(),
                launch: None,
            },
            AskRoute::Elicitation { once: Vec::new() },
        ];
        let mut config = Config::default();
        for (setting, normal, personal) in [
            (
                OutsideProject::Allow,
                OutsideRoots::Allow,
                OutsideRoots::Ask,
            ),
            (OutsideProject::Ask, OutsideRoots::Ask, OutsideRoots::Ask),
            (
                OutsideProject::Refuse,
                OutsideRoots::Deny,
                OutsideRoots::Deny,
            ),
        ] {
            config.file_access.outside_project = setting;
            {
                let _route = personal_opencode_ask_route(Vec::new());
                assert_eq!(OutsideRoots::for_request(&config, false), personal);
                assert_eq!(OutsideRoots::for_request(&config, true), OutsideRoots::Deny);
                for route in &other_routes {
                    let _nested = ask_route_guard(Some(route.clone()));
                    assert_eq!(
                        OutsideRoots::for_request(&config, false),
                        normal,
                        "{route:?}"
                    );
                }
                assert_eq!(OutsideRoots::for_request(&config, false), personal);
            }
            assert_eq!(OutsideRoots::for_request(&config, false), normal);
        }
    }

    #[test]
    fn personal_pi_keeps_its_configured_allow_without_saved_grants() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let root = base.join("project");
        let outside = base.join("outside.txt");
        let mut config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        let blocked = base.join("closed.txt");
        config.sandbox.read_deny = vec![blocked.clone()];
        let _denial = scope_grants_guard(Some(ScopeGrantsDenial::UnknownScopeKind));
        let _route = personal_pi_ask_route(Vec::new(), false);
        for (setting, expected) in [
            (OutsideProject::Allow, AccessDecision::Allow),
            (OutsideProject::Ask, AccessDecision::Ask),
            (
                OutsideProject::Refuse,
                AccessDecision::Deny(AccessDenial::ScopeGrants(
                    ScopeGrantsDenial::UnknownScopeKind,
                )),
            ),
        ] {
            config.file_access.outside_project = setting;
            let policy = AccessPolicy::from_config(
                &config,
                &base.join("store"),
                vec![root.clone()],
                &base.join("home"),
            );
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &outside, false),
                expected
            );
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &blocked, false),
                AccessDecision::Deny(AccessDenial::Floor)
            );
        }
        let _managed = ask_route_guard(Some(AskRoute::Elicitation { once: Vec::new() }));
        config.file_access.outside_project = OutsideProject::Allow;
        let policy =
            AccessPolicy::from_config(&config, &base.join("store"), vec![root], &base.join("home"));
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &outside, false),
            AccessDecision::Ask
        );
    }

    #[test]
    fn outside_project_read_allowance_does_not_open_network_shares_or_delegation() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::policy_path::policy_path(dir.path());
        let root = home.join("project");
        let config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        let mut policy =
            AccessPolicy::from_config(&config, &home.join("storage"), vec![root], &home);
        policy.allow_head_file_reads();
        let outside = home.join("outside");
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &outside, false),
            AccessDecision::Allow
        );
        assert_eq!(
            policy.decide_by_text(AccessOperation::Read, &outside),
            AccessDecision::Ask
        );
        assert_eq!(
            policy.decide_capability(AccessOperation::Read, GrantKind::Subtree, &outside),
            AccessDecision::Ask
        );
        assert_eq!(
            policy.decide_resolved(AccessOperation::Write, &outside, false),
            AccessDecision::Ask
        );
        for route in [
            AskRoute::Fork {
                tool: "read".into(),
            },
            AskRoute::Deny,
        ] {
            let _route = ask_route_guard(Some(route));
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &outside, false),
                AccessDecision::Ask
            );
        }
        let temp = home.join("temp");
        let scratch = temp.join("other-sessions");
        policy.allow_head_temp(Some(&[temp]));
        policy.standalone_managed_temp_roots = vec![scratch.clone()];
        let path = scratch.join("output.txt");
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &path, false),
            AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                &path,
                temp::TempReason::OtherSessionScratch
            )))
        );
    }

    #[test]
    fn outside_project_allow_does_not_create_delegable_capabilities() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let root = base.join("project");
        let mut config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        for setting in [OutsideProject::Ask, OutsideProject::Allow] {
            config.file_access.outside_project = setting;
            for kind in [GrantKind::File, GrantKind::Subtree] {
                let mut policy = AccessPolicy::from_config(
                    &config,
                    &base.join("store"),
                    vec![root.clone()],
                    &base.join("home"),
                );
                let grant = AccessGrant {
                    path: base.join("outside"),
                    kind,
                    operation: AccessOperation::Write,
                };
                assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
                policy.mode = ApprovalMode::FullAccess;
                assert_eq!(policy.head_policy(&grant), HeadPolicy::Allow);
                policy.mode = ApprovalMode::Ask;
                policy.grants.push(grant.clone());
                assert_eq!(policy.head_policy(&grant), HeadPolicy::Allow);
            }
        }
    }

    #[test]
    fn outside_project_allow_keeps_earlier_refusals_and_refuse_keeps_grants() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let root = base.join("project");
        let mut config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        config.file_access.outside_project = OutsideProject::Allow;
        let denied = base.join("blocked.txt");
        config.sandbox.read_deny = vec![denied.clone()];
        let mut policy = AccessPolicy::from_config(
            &config,
            &base.join("store"),
            vec![root.clone()],
            &base.join("home"),
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide_resolved(operation, &denied, false),
                AccessDecision::Deny(AccessDenial::Floor)
            );
        }

        let outside = base.join("outside.txt");
        policy.mode = ApprovalMode::ReadOnly;
        assert_eq!(
            policy.decide_resolved(AccessOperation::Write, &outside, false),
            AccessDecision::Deny(AccessDenial::ReadOnly)
        );
        policy.mode = ApprovalMode::Ask;

        let managed = base.join("temp/managed");
        let scratch = managed.join("other/session.txt");
        policy.standalone_temp_guard_roots = vec![base.join("temp")];
        policy.standalone_managed_temp_roots = vec![managed];
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &scratch, false),
            AccessDecision::Deny(AccessDenial::UnsafeTemp(temp::TempDenial::new(
                &scratch,
                temp::TempReason::OtherSessionScratch
            )))
        );

        config.file_access.outside_project = OutsideProject::Refuse;
        let mut policy =
            AccessPolicy::from_config(&config, &base.join("store"), vec![root], &base.join("home"));
        policy.grants.push(AccessGrant {
            path: outside.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        });
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide_resolved(operation, &outside, false),
                AccessDecision::Allow
            );
        }
    }

    #[test]
    fn outside_project_scope_grants_denial_preserves_early_exemptions() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let main = base.join("project");
        let linked = base.join("linked");
        let admin = main.join(".git/worktrees/linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", linked.join(".git").display()),
        )
        .unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let linked_file = linked.join("source.rs");
        std::fs::write(&linked_file, "fn fixture() {}\n").unwrap();
        let temp_root = base.join("scratch");
        let temp_file = temp_root.join("safe.txt");
        let saved_file = base.join("saved.txt");

        let mut config = Config {
            project_root: Some(main.clone()),
            ..Config::default()
        };
        let cache = linked_worktree::ProjectCache::default();
        let reason = ScopeGrantsDenial::Flow;
        for retained in [true, false] {
            for setting in [
                OutsideProject::Ask,
                OutsideProject::Allow,
                OutsideProject::Refuse,
            ] {
                config.file_access.outside_project = setting;
                let mut policy = AccessPolicy::from_config(
                    &config,
                    &base.join("store"),
                    vec![main.clone()],
                    Path::new(""),
                );
                policy.set_linked_worktrees(Some(cache.for_root(&main, Path::new(""))));
                policy.standalone_temp_roots = vec![temp_root.clone()];
                policy.grants.push(AccessGrant {
                    path: saved_file.clone(),
                    kind: GrantKind::File,
                    operation: AccessOperation::Read,
                });
                policy.scope_grants_denial = retained.then_some(reason);
                let _ambient = scope_grants_guard((!retained).then_some(reason));
                let refuse = AccessDecision::Deny(AccessDenial::ScopeGrants(reason));
                let (exempt, saved) = if setting == OutsideProject::Refuse {
                    (refuse.clone(), refuse)
                } else {
                    (AccessDecision::Allow, AccessDecision::Ask)
                };
                for path in [&temp_file, &linked_file] {
                    assert_eq!(
                        policy.decide_resolved(AccessOperation::Read, path, false),
                        exempt,
                        "setting {setting:?}, retained={retained}: {path:?}"
                    );
                }
                assert_eq!(
                    policy.decide_resolved(AccessOperation::Read, &saved_file, false),
                    saved,
                    "setting {setting:?}, retained={retained}"
                );
            }
        }
    }

    #[test]
    fn worker_checkout_path_uses_own_checkout_depth() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let home = policy_path(temp.path());
        let base = home
            .join(cortexkit_data::HOME_DATA_DIR)
            .join(cortexkit_data::WORKTREES);
        let normalize = crate::path_identity::normalize_path;
        let own = normalize(&base.join("repo/group/hash/own"));
        let other = normalize(&base.join("another/group/hash/sibling"));
        let path = normalize(&other.join("nested/file.rs"));
        let mut policy = AccessPolicy::from_config(
            &Config::default(),
            &home.join("storage"),
            vec![own.clone()],
            &home,
        );
        assert_eq!(policy.outside_worker_checkout(&path), None);

        policy.install_scope_grants(Vec::new(), crate::db::access_grants::ScopeRole::Worker);
        for path in [&path, &other] {
            assert_eq!(
                policy.outside_worker_checkout(path),
                Some((own.as_path(), other.clone()))
            );
        }
        for path in [
            own.join("nested/file.rs"),
            other.parent().unwrap().to_path_buf(),
            home.join("another/group/hash/sibling/file.rs"),
        ] {
            assert_eq!(policy.outside_worker_checkout(&normalize(&path)), None);
        }
    }

    #[test]
    fn cortexkit_data_file_rules_are_absolute_even_in_a_project_root() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let home = policy_path(temp.path());
        let data = home.join(".local/share/cortexkit");
        let policy = AccessPolicy::from_config(
            &Config::default(),
            &data.join("aft"),
            vec![data.clone()],
            &home,
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            for name in [
                "run/daemon.sock",
                "signing/actor.json",
                "module/nested/caps.db",
                "module/caps.db-wal",
                "module/caps.sqlite-shm",
                "module/caps.db3-journal",
                "module/caps.sqlite3",
                "module/caps.db.20261123T223158Z",
                "module/caps.sqlite.20261123T223158Z",
                "module/caps.sqlite3.20261123T223158Z-wal",
                "module/auth-ToKeN.json",
                "module/SECRET",
                "module/credentials.json",
                "module/probe.PEM",
                "module/probe.p12",
                "module/probe.key",
                "module/probe.jwt",
                "module/probe.nk",
                "module/probe.creds",
                "ckbus/actor.jwt",
                "nats/server.db",
            ] {
                let path = data.join(name);
                assert_eq!(
                    policy.decide(operation, &path, false),
                    AccessDecision::Deny(AccessDenial::Floor),
                    "{name}"
                );
            }
            for name in [
                "module/notes.md",
                "module/probe.db3.old",
                "module/caps.db-journal-wal",
                "runner/dev.json",
            ] {
                assert_eq!(
                    policy.decide(operation, &data.join(name), false),
                    AccessDecision::Allow,
                    "{name}"
                );
            }
        }
        for name in ["ckbus", "nats", "nats-hub"] {
            let path = data.join(name).join("public.json");
            assert_eq!(
                policy.decide(AccessOperation::Read, &path, false),
                AccessDecision::Allow
            );
            assert_eq!(
                policy.decide_tree_write(&path),
                AccessDecision::Deny(AccessDenial::Floor)
            );
            assert_eq!(policy.floor_denial_message(AccessOperation::Write, &path, &path, false),
                format!("path '{}' is in a CortexKit message-bus data folder. AFT's file tools never write there, because the module rewrites these files while it runs.", path.display()));
        }
    }

    #[test]
    fn cortexkit_data_full_floor_keeps_only_owned_artifact_reads_and_carveouts() {
        let temp = tempfile::tempdir().unwrap();
        let home = policy_path(temp.path()).join("home");
        let data = home.join(cortexkit_data::HOME_DATA_DIR);
        let storage = data.join("aft");
        let mut config = Config::default();
        config.sandbox.close_cortexkit_data = true;
        let policy = AccessPolicy::from_config(&config, &storage, vec![home.clone()], &home);

        for path in [&data, &data.join("module/note.txt"), &data.join("note.txt")] {
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                assert_eq!(
                    policy.decide(operation, path, false),
                    AccessDecision::Deny(AccessDenial::Floor),
                    "{} should be closed even inside a project root",
                    path.display()
                );
            }
        }
        let module_file = data.join("module/note.txt");
        assert_eq!(
            policy.floor_denial_message(AccessOperation::Read, &module_file, &module_file, false),
            format!("path '{}' is in the module module's data folder. AFT's file tools never open it, because it can hold live databases. Use the module module's own commands, or ask the agent that owns it.", module_file.display())
        );

        for artifact in [
            storage.join("tasks/command.stdout"),
            storage.join("output/tool.txt"),
        ] {
            assert_eq!(
                policy.decide(AccessOperation::Read, &artifact, true),
                AccessDecision::Allow
            );
            assert_eq!(
                policy.decide(AccessOperation::Read, &artifact, false),
                AccessDecision::Deny(AccessDenial::Floor)
            );
            assert_eq!(
                policy.decide(AccessOperation::Write, &artifact, true),
                AccessDecision::Deny(AccessDenial::Floor)
            );
        }
        for relative in ["staging/note.txt", "alfonso/worktrees/checkout/src/lib.rs"] {
            // File tools strip the `\\?\` prefix returned by Windows
            // `fs::canonicalize` before comparing paths to policy roots.
            let identity = policy_path(&data.join(relative));
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &identity, false),
                AccessDecision::Allow,
                "{relative} should remain readable"
            );
        }
    }

    #[test]
    fn cortexkit_data_worker_shell_keeps_its_preexisting_denies_and_grant_floor() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let home = policy_path(dir.path());
        // Join one component at a time: the policy builds its paths that way,
        // and the comparison below is byte-exact, so "/" must not reach Windows.
        let data = home.join(".local").join("share").join("cortexkit");
        let store = data.join("aft");
        let project = home.join("worktree");
        let external = data.join("other-module");
        for path in [&project, &external] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut policy =
            AccessPolicy::from_config(&Config::default(), &store, vec![project], &home);
        policy.install_scope_grants(
            [AccessOperation::Read, AccessOperation::Write]
                .map(|operation| AccessGrant {
                    path: external.clone(),
                    operation,
                    kind: GrantKind::Subtree,
                })
                .to_vec(),
            crate::db::access_grants::ScopeRole::Worker,
        );
        let profile = policy.compile_shell(home.clone(), vec![], vec![]).unwrap();
        let expected = [
            data.clone(),
            home.join(".local").join("state").join("cortexkit"),
            store,
            data.join("run").join("subc-connection.json"),
        ];
        let actual: Vec<_> = profile
            .data_policy
            .deny
            .iter()
            .filter(|path| path.starts_with(&home))
            .collect();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide(operation, &external, false),
                AccessDecision::Allow
            );
            assert!(!policy.shell_grants(operation).contains(&external));
        }
        assert!(!profile.data_policy.read_allow.contains(&external));
        assert!(!profile.data_policy.write_allow.contains(&external));
    }

    #[test]
    fn cortexkit_data_and_settings_take_normal_rules_but_state_keeps_its_floor() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let home = policy_path(dir.path());
        let policy = AccessPolicy::from_config(
            &Config::default(),
            &home.join(".local/share/cortexkit/aft"),
            vec![home.join(".config/cortexkit")],
            &home,
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide(operation, &home.join(".config/cortexkit/x.jsonc"), false),
                AccessDecision::Allow
            );
            assert_eq!(
                policy.decide(
                    operation,
                    &home.join(".local/share/cortexkit/module/x.jsonc"),
                    false
                ),
                AccessDecision::Ask
            );
            assert_eq!(
                policy.decide(
                    operation,
                    &home.join(".local/state/cortexkit/module/x.jsonc"),
                    false
                ),
                AccessDecision::Deny(AccessDenial::Floor)
            );
        }
    }

    #[test]
    fn protected_folder_refusal_words_match_table() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let home = policy_path(dir.path());
        let storage = home.join(".local/share/cortexkit/aft");
        let mut config = Config::default();
        config.sandbox.read_deny.push(home.join("denied"));
        let policy = AccessPolicy::from_config(&config, &storage, vec![], &home);
        let data_denial = "AFT's file tools never open files in the CortexKit data folder (~/.local/share/cortexkit/), because modules keep live databases there. Ask the owner of the CortexKit daemon about '<path>'.";
        for (relative, expected) in [
            (".local/share/cortexkit/synapse/memory.db", "path '<path>' belongs to a CortexKit database. AFT's file tools never open it, because modules manage their own databases. Use the owning module's own commands."),
            (".local/share/cortexkit/synapse/api-ToKeN", "path '<path>' is a CortexKit credential file. AFT's file tools never open it, because it may contain passwords, tokens or keys."),
            (".local/share/cortexkit/run/probe.json", data_denial),
            (".local/share/cortexkit/signing/probe.json", data_denial),
            (".local/state/cortexkit/alfonso/state.json", "path '<path>' is in the alfonso module's state folder. AFT's file tools never open it. Use the alfonso module's own commands, or ask the agent that owns it."),
            (".local/share/cortexkit/aft/aft.db", "path '<path>' is in AFT's own storage, which file tools never open. For a shell task's output, use bash_status."),
            ("denied", "path '<path>' is denied by the access policy floor"),
            (".ssh/id_ed25519", "'<path>' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person."),
            (".local/share/cortexkit/run/subc-connection.json", "path '<path>' is denied by the access policy floor"),
            (".local/state/cortexkit", "path '<path>' is denied by the access policy floor"),
        ] {
            let identity = home.join(relative);
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                assert_eq!(policy.decide(operation, &identity, false), AccessDecision::Deny(AccessDenial::Floor));
                assert_eq!(policy.floor_denial_message(operation, &identity, &identity, false), expected.replace("<path>", &identity.display().to_string()));
            }
        }
        let storage_path = storage.join("aft.db");
        let error = crate::error::AftError::DeniedFloor {
            path: storage_path.display().to_string(),
        }
        .to_error_json();
        assert_eq!(error["code"], "denied_floor");
        assert_eq!(error["message"], format!("path '{}' is in AFT's own storage, which file tools never open. For a shell task's output, use bash_status.", storage_path.display()));
    }

    #[test]
    fn carrier_scope_grants_guard_is_nested_thread_local_and_unwind_safe() {
        use super::{scope_grants_denial, scope_grants_guard, ScopeGrantsDenial};
        assert_eq!(scope_grants_denial(), None);
        {
            let _outer = scope_grants_guard(Some(ScopeGrantsDenial::NotSessionHost));
            {
                let _inner = scope_grants_guard(None);
                assert_eq!(
                    scope_grants_denial(),
                    Some(ScopeGrantsDenial::NotSessionHost)
                );
            }
            assert_eq!(
                scope_grants_denial(),
                Some(ScopeGrantsDenial::NotSessionHost)
            );
            assert_eq!(
                std::thread::spawn(scope_grants_denial).join().unwrap(),
                None
            );
        }
        assert_eq!(scope_grants_denial(), None);
        let _ = std::panic::catch_unwind(|| {
            let _guard = scope_grants_guard(Some(ScopeGrantsDenial::NotSessionHost));
            panic!("exercise scope-grant guard unwinding");
        });
        assert_eq!(scope_grants_denial(), None);
    }

    #[test]
    fn carrier_scope_grants_guard_masks_existing_and_captured_policies_only_while_installed() {
        use super::*;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        // Callers resolve targets before deciding access; temp roots can be
        // aliases (/var on macOS, short or verbatim paths on Windows).
        let outside_path = policy_path(outside.path());
        let grant = AccessGrant {
            path: outside_path.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        };
        let mut existing = policy(root.path(), &root.path().join("store"));
        existing.outside = AccessDecision::Deny(AccessDenial::OutsideRoots);
        existing.install_scope_grants(vec![grant.clone()], Default::default());
        assert_eq!(
            existing.decide(AccessOperation::Read, &outside_path, false),
            AccessDecision::Allow
        );
        let captured;
        {
            let _guard = scope_grants_guard(Some(ScopeGrantsDenial::NotSessionHost));
            assert_eq!(
                existing.decide(AccessOperation::Read, &outside_path, false),
                AccessDecision::Deny(AccessDenial::ScopeGrants(ScopeGrantsDenial::NotSessionHost))
            );
            let mut policy = existing.clone();
            policy.install_scope_grants(vec![grant], Default::default());
            captured = policy;
        }
        assert_eq!(
            existing.decide(AccessOperation::Read, &outside_path, false),
            AccessDecision::Allow
        );
        assert_eq!(
            std::thread::spawn(move || captured.decide(
                AccessOperation::Read,
                &outside_path,
                false
            ))
            .join()
            .unwrap(),
            AccessDecision::Deny(AccessDenial::ScopeGrants(ScopeGrantsDenial::NotSessionHost))
        );
    }

    #[cfg(unix)]
    #[test]
    fn environment_store_denies_resolve_dotdot_and_symlink_targets() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("target/nested")).unwrap();
        std::os::unix::fs::symlink(base.join("target/nested"), base.join("alias")).unwrap();
        for (variable, suffix) in [
            ("SUBC_CONNECTION_FILE", "connection.json"),
            ("XDG_RUNTIME_DIR", "runtime/subc-connection.json"),
            ("XDG_DATA_HOME", "data/cortexkit"),
            ("XDG_STATE_HOME", "state/cortexkit"),
        ] {
            let leaf = match variable {
                "SUBC_CONNECTION_FILE" => "connection.json",
                "XDG_RUNTIME_DIR" => "runtime",
                "XDG_DATA_HOME" => "data",
                _ => "state",
            };
            let value = base.join("alias/..").join(leaf);
            let expected = base.join("target").join(suffix);
            for exists in [false, true] {
                if exists {
                    std::fs::create_dir_all(expected.parent().unwrap()).unwrap();
                    std::fs::write(&expected, "private").unwrap();
                }
                let denies = super::environment_private_store_denies(|key| {
                    (key == variable).then(|| value.clone().into_os_string())
                });
                assert_eq!(
                    denies,
                    vec![expected.clone()],
                    "{variable}, exists={exists}"
                );
            }
        }
        let denies = super::environment_private_store_denies(|key| {
            (key == "XDG_DATA_HOME").then(|| base.join("alias").into_os_string())
        });
        assert!(denies.contains(&base.join("alias/cortexkit")), "{denies:?}");
        assert!(
            denies.contains(&base.join("target/nested/cortexkit")),
            "{denies:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn environment_store_denies_skip_only_unresolvable_entries() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let link = base.join("loop");
        std::os::unix::fs::symlink(&link, &link).unwrap();
        let denies = super::environment_private_store_denies(|key| match key {
            "XDG_DATA_HOME" => Some(link.clone().into_os_string()),
            "XDG_STATE_HOME" => Some(base.join("state").into_os_string()),
            _ => None,
        });
        assert_eq!(denies, vec![base.join("state/cortexkit")]);
    }

    use super::*;

    #[test]
    fn grants_head_policy_requires_every_descendant_and_operation() {
        let dir = tempfile::tempdir().unwrap();
        let root = policy_path(&dir.path().join("root"));
        let mut policy = AccessPolicy::from_config(
            &Config::default(),
            &dir.path().join("store"),
            vec![root.clone()],
            &dir.path().join("home"),
        );
        let mut grant = AccessGrant {
            path: root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        };
        assert_eq!(policy.head_policy(&grant), HeadPolicy::Allow);
        policy.absolute_floor.push(root.join("future-secret"));
        assert_eq!(
            policy.decide(AccessOperation::Read, &root, false),
            AccessDecision::Allow
        );
        assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
        grant.operation = AccessOperation::Write;
        assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
        policy.absolute_floor.clear();
        policy.roots.clear();
        policy.private_stores.read_allow.clear();
        policy.private_stores.write_allow.clear();
        policy.grants.push(AccessGrant {
            operation: AccessOperation::Read,
            ..grant.clone()
        });
        assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
        grant.operation = AccessOperation::Read;
        assert_eq!(policy.head_policy(&grant), HeadPolicy::Allow);
        grant.path = root.with_file_name("root-sibling");
        assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
    }

    #[test]
    fn grants_head_policy_does_not_delegate_a_private_store_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let root = policy_path(dir.path());
        let policy = policy(&root.join("own"), &root.join("store"));
        let grant = AccessGrant {
            path: root,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        };
        assert_eq!(policy.head_policy(&grant), HeadPolicy::NotHeld);
        assert_eq!(
            policy.decide_capability(grant.operation, grant.kind, &grant.path),
            AccessDecision::Deny(AccessDenial::Floor)
        );
    }

    #[test]
    fn grants_file_does_not_hold_a_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(&dir.path().join("root"), &dir.path().join("store"));
        let target = policy_path(&dir.path().join("outside"));
        policy.grants.push(AccessGrant {
            path: target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        });
        assert_eq!(policy.decide_tree_write(&target), AccessDecision::Allow);
        assert_eq!(
            policy.decide_capability(AccessOperation::Write, GrantKind::Subtree, &target),
            AccessDecision::Ask
        );
    }

    #[test]
    fn project_controls_do_not_treat_a_missing_exact_file_as_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        let target = base.join("missing.json");
        let mut policy = policy(&root, &base.join("store"));
        policy.set_project_control_mode(Some(crate::config::SandboxMode::Strict));
        policy.grants.push(AccessGrant {
            path: target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        });
        assert_eq!(
            policy.decide_file_write(&target, &target, true),
            AccessDecision::Allow
        );
    }

    fn policy(root: &Path, store: &Path) -> AccessPolicy {
        let config = Config::default();
        AccessPolicy::from_config(&config, store, vec![policy_path(root)], &root.join("home"))
    }

    fn assert_read_scope_floor(relative: &str) {
        let dir = tempfile::tempdir().unwrap();
        let home = policy_path(&dir.path().join("home"));
        let storage = home.join(".local/share/cortexkit/aft");
        let target = home.join(relative);
        let mut policy = AccessPolicy::from_config(
            &Config::default(),
            &storage,
            vec![dir.path().join("worktree")],
            &home,
        );
        let grant = AccessGrant {
            path: home,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        };
        assert!(grant.covers(AccessOperation::Read, &target));
        policy.grants.push(grant);
        assert_eq!(
            policy.decide(AccessOperation::Read, &target, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
    }

    #[test]
    fn scope_read_grant_cannot_admit_credentials() {
        assert_read_scope_floor(".ssh/id_ed25519");
    }

    #[test]
    fn cortexkit_data_scope_read_grant_cannot_admit_database() {
        assert_read_scope_floor(".local/share/cortexkit/alfonso/prompts/private.db");
    }

    #[test]
    fn scope_read_grant_cannot_admit_environment_bin() {
        assert_read_scope_floor(".local/share/cortexkit/aft/bash/task/control/environment.bin");
    }

    #[test]
    fn cortexkit_data_worker_worktree_fixtures_keep_ordinary_access() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let store = home.join(".local/share/cortexkit/aft");
        let worktree = home.join(".local/share/cortexkit/alfonso/worktrees/pool/bg_x");
        let private = home.join(".local/share/cortexkit/alfonso/prompts/token-fixture");
        let project = root.path().join("project");
        let policy = AccessPolicy::from_config(
            &Config::default(),
            &store,
            vec![policy_path(&project), policy_path(&worktree)],
            &home,
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            for name in ["src/lib.rs", "fixtures/sample.db", "fixtures/token-test"] {
                assert_eq!(
                    policy.decide(operation, &policy_path(&worktree.join(name)), false),
                    AccessDecision::Allow
                );
                assert_eq!(
                    policy.decide(
                        operation,
                        &policy_path(&worktree.with_file_name("bg_neighbor").join(name)),
                        false
                    ),
                    AccessDecision::Ask
                );
            }
            for denied in [&private, &store.join("aft.db")] {
                assert_eq!(
                    policy.decide(operation, &policy_path(denied), false),
                    AccessDecision::Deny(AccessDenial::Floor),
                    "{}",
                    denied.display()
                );
            }
        }
    }

    #[test]
    fn absolute_floor_overrides_full_access_and_covering_grant() {
        let root = tempfile::tempdir().unwrap();
        let mut policy = policy(root.path(), &root.path().join("store"));
        let target = root.path().join("blocked");
        policy.absolute_floor.push(target.clone());
        policy.outside = AccessDecision::Allow;
        policy.mode = ApprovalMode::FullAccess;
        policy.grants.push(AccessGrant {
            path: target.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        });
        assert_eq!(
            policy.decide(AccessOperation::Read, &target, true),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(AccessOperation::Write, &target, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
    }

    #[test]
    fn storage_floor_grants_and_project_roots_cannot_add_carve_outs() {
        let root = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        // Production callers pass canonical policy identities. On macOS the temp
        // directory is reached through the /var -> /private/var link, so use the
        // same identity here.
        let outside = policy_path(outside_dir.path());
        let mut policy = policy(root.path(), &outside);
        policy.outside = AccessDecision::Allow;
        policy.shell_write_allow.push(outside.clone());
        policy.grants.push(AccessGrant {
            path: outside.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        });
        assert_eq!(
            policy.decide(AccessOperation::Read, &outside, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(AccessOperation::Write, &outside, true),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(AccessOperation::Read, &outside, true),
            AccessDecision::Allow
        );
        policy.private_stores.read_allow.push(outside.clone());
        assert_eq!(
            policy.decide(AccessOperation::Read, &outside, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(AccessOperation::Write, &outside, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
    }

    #[test]
    fn shell_compiler_excludes_file_grants_and_unresolved_asks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("approved-file");
        std::fs::write(&file, "file").unwrap();
        let directory = outside.path().join("approved-directory");
        std::fs::create_dir(&directory).unwrap();
        let ungranted = outside.path().join("ungranted-directory");
        std::fs::create_dir(&ungranted).unwrap();
        let file_kind_directory = outside.path().join("file-kind-directory");
        std::fs::create_dir(&file_kind_directory).unwrap();
        let denied_directory = outside.path().join("denied-directory");
        std::fs::create_dir(&denied_directory).unwrap();
        let temp = root.path().join("temp");
        std::fs::create_dir(&temp).unwrap();
        let mut policy = policy(root.path(), &root.path().join("store"));
        policy.absolute_floor.push(denied_directory.join("floor"));
        policy.grants = vec![
            AccessGrant {
                path: file_kind_directory,
                kind: GrantKind::File,
                operation: AccessOperation::Write,
            },
            AccessGrant {
                path: denied_directory,
                kind: GrantKind::Subtree,
                operation: AccessOperation::Write,
            },
            AccessGrant {
                path: file.clone(),
                kind: GrantKind::File,
                operation: AccessOperation::Write,
            },
            AccessGrant {
                path: outside.path().join("future-file"),
                kind: GrantKind::File,
                operation: AccessOperation::Write,
            },
            AccessGrant {
                path: directory.clone(),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Write,
            },
            AccessGrant {
                path: outside.path().join("missing-directory"),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Write,
            },
        ];
        assert_eq!(
            policy.decide(AccessOperation::Write, &file, false),
            AccessDecision::Allow
        );
        assert_eq!(
            policy.decide(AccessOperation::Read, &file, false),
            AccessDecision::Allow
        );
        let ungranted = crate::policy_path::policy_path(&ungranted);
        assert_eq!(
            policy.decide(AccessOperation::Write, &ungranted, false),
            AccessDecision::Ask
        );
        let ask = policy
            .compile_shell(temp.clone(), Vec::new(), Vec::new())
            .unwrap();
        assert_eq!(
            ask.writable_roots,
            vec![
                root.path().canonicalize().unwrap(),
                directory.canonicalize().unwrap()
            ]
        );

        policy.outside = AccessDecision::Allow;
        assert_eq!(
            policy.decide(AccessOperation::Write, &ungranted, false),
            AccessDecision::Allow
        );
        let allow = policy.compile_shell(temp, Vec::new(), Vec::new()).unwrap();
        assert_eq!(allow.writable_roots, ask.writable_roots);
        assert_eq!(allow.data_policy.write_allow, ask.data_policy.write_allow);
        for profile in [ask, allow] {
            assert!(!profile
                .write_allow_roots()
                .iter()
                .any(|path| file.starts_with(path) || ungranted.starts_with(path)));
            assert!(!profile
                .data_policy
                .write_allow
                .iter()
                .any(|path| ungranted.starts_with(path)));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn floor_matching_uses_native_case_insensitive_components() {
        let root = tempfile::tempdir().unwrap();
        let mut policy = policy(root.path(), &root.path().join("store"));
        policy.outside = AccessDecision::Allow;
        policy
            .absolute_floor
            .push(root.path().join("private-Ω/Secret.txt"));
        let alias = root.path().join("PRIVATE-ω/secret.TXT");
        assert_eq!(
            policy.decide(AccessOperation::Write, &alias, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(AccessOperation::Read, &alias, true),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        assert_eq!(
            policy.decide(
                AccessOperation::Write,
                &root.path().join("PRIVATE-ω/secret.TXT-sibling"),
                false
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn user_read_deny_does_not_become_a_shell_write_floor() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("worktree");
        let denied = root.join("private");
        let temp = fixture.path().join("task-temp");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::create_dir(&temp).unwrap();
        let mut config = Config::default();
        config.sandbox.read_deny = vec![denied.clone()];
        let policy = AccessPolicy::from_config(
            &config,
            &fixture.path().join("store"),
            vec![root.clone()],
            &fixture.path().join("home"),
        );
        let profile = policy.compile_shell(temp, Vec::new(), Vec::new()).unwrap();
        let denied = denied.canonicalize().unwrap();
        assert!(profile.read_deny.contains(&denied));
        assert!(
            !profile.write_deny.contains(&denied),
            "user read_deny must not reject an enclosing writable project"
        );
        assert_eq!(profile.writable_roots, vec![root.canonicalize().unwrap()]);
    }

    #[test]
    fn subtree_matching_uses_whole_components() {
        let root = tempfile::tempdir().unwrap();
        let mut policy = policy(&root.path().join("own"), &root.path().join("store"));
        let granted = root.path().join("a/b");
        policy.grants.push(AccessGrant {
            path: granted.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        });
        assert_eq!(
            policy.decide(AccessOperation::Read, &granted.join("c"), false),
            AccessDecision::Allow
        );
        assert_eq!(
            policy.decide(AccessOperation::Write, &granted.join("c"), false),
            AccessDecision::Ask
        );
        assert_eq!(
            policy.decide(AccessOperation::Read, &root.path().join("a/bc"), false),
            AccessDecision::Ask
        );
    }
}

#[cfg(test)]
#[path = "access_policy_worker_rust_tests.rs"]
mod worker_rust_tests;

#[cfg(test)]
#[path = "access_policy_workspace_tests.rs"]
mod workspace_tests;
