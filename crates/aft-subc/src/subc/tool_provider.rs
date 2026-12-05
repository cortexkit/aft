//! The v1 catalog and admission boundary, separate from plugin tool forwarding.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
use cortexkit_role_tool_provider::call::SchemaPin;
use cortexkit_role_tool_provider::{
    call::check_versioned_call,
    catalog::{
        check_model_param, composition_digest, schema_digest, select_tools, session_capabilities,
        system_text_digest, CatalogAnswer, CatalogRequest, CatalogTool, Reply, SystemTextAnswer,
    },
    describe::{Major, RoleDescribe},
    errors, SystemTextFacts,
};
use serde_json::{json, Value};
use subc_protocol::ErrorBody;

use super::manifest;
use crate::hashline::integration::RegistrationRequest;

mod admission_close;
mod attach;
pub(super) mod guidance;
mod ledger_admission;
mod ledger_stop;
mod route_order;
mod shell_detaches;
pub(super) mod versions;
pub(super) use shell_detaches::ShellDetaches;
#[cfg(test)]
mod late_results_tests;
#[cfg(test)]
mod ledger_edge_tests;
#[path = "remote_pins.rs"]
pub(super) mod remote_pins;

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    pub static ADMISSION_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRole {
    Legacy,
    ToolProviderV1,
}

/// Only an explicit bind declaration selects v1; a call's pins and harness do not.
/// The daemon forwards the consumer's route-open `role_versions` unchanged.
pub fn route_role(versions: Option<&BTreeMap<String, String>>) -> Result<RouteRole, ErrorBody> {
    match versions.and_then(|versions| versions.get("tool-provider")) {
        None => Ok(RouteRole::Legacy),
        Some(version) if version == "v1" => Ok(RouteRole::ToolProviderV1),
        Some(_) => Err(ErrorBody::new(
            "unsupported_role_version",
            "AFT serves tool-provider versions [\"v1\"]",
        )
        .with_detail(json!({"versions": ["v1"]}))),
    }
}

pub fn recognized_operation(op: &str) -> bool {
    matches!(
        op,
        "role.describe"
            | "tool.catalog"
            | "tool.views"
            | "tool.call"
            | "tool.withdraw"
            | "tool.yield"
            | cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION
            | "late_results"
            | "late_results.ack"
            | "grants.list"
            | "grants.revoke"
    )
}

/// The call-ledger carrier a route principal records its calls under.
pub(super) fn ledger_carrier(principal: &crate::sandbox_spawn::AuthenticatedPrincipal) -> String {
    match principal {
        crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { principal_id, .. } => {
            principal_id.clone().unwrap_or_else(|| "absent".into())
        }
        crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty => "first-party".into(),
    }
}

/// Reserve one approved start at the committed DispatchStarted boundary. An
/// earlier end refuses it; an end after commit leaves the call in flight, even
/// if its native handler has not entered yet. Do not extend these registry/run
/// leases around dispatch, which can take task locks in the reverse direction.
pub(super) fn begin_approved_call(
    ctx: &crate::context::AppContext,
    key: &crate::db::call_ledger::Key,
    request_id: &str,
    identity: &super::RouteIdentity,
) -> Result<(), crate::protocol::Response> {
    let started = (|| {
        let db = ctx
            .db()
            .ok_or_else(|| "Call ledger is unavailable".to_owned())?;
        let conn = db
            .lock()
            .map_err(|_| "Call ledger database mutex is poisoned".to_owned())?;
        let Some(stamp) = identity.scope.as_ref() else {
            return Ok(false);
        };
        let begin = || {
            if identity
                .run_scope
                .get()
                .is_some_and(|scope| scope.revoked())
            {
                return Ok(false);
            }
            crate::db::call_ledger::begin_approved(&conn, key).map_err(|error| error.to_string())
        };
        let live_begin = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(begin),
            None => Some(begin()),
        };
        ctx.bash_background()
            .with_live_scope(stamp, live_begin)
            .flatten()
            .unwrap_or(Ok(false))
    })();
    match started {
        Ok(true) => Ok(()),
        result => Err(crate::protocol::Response::error(
            request_id,
            "database_unavailable",
            match result {
                Err(error) => error,
                _ => "Durable authorization transition was not applied".to_owned(),
            },
        )),
    }
}

pub fn check_program_scope(
    ctx: &crate::context::AppContext,
    request_id: &str,
    identity: &super::RouteIdentity,
) -> Result<(), crate::protocol::Response> {
    let allowed = (|| -> Result<bool, String> {
        let db = ctx.db();
        let conn = match db.as_ref() {
            Some(db) => Some(
                db.lock()
                    .map_err(|_| "Call ledger database mutex is poisoned".to_owned())?,
            ),
            None => None,
        };
        let Some(stamp) = identity.scope.as_ref() else {
            return Ok(false);
        };
        let check = || match conn.as_ref() {
            Some(conn) => crate::db::access_grants::scope_ended(
                conn,
                &super::access_grants::scope_key(identity),
            )
            .map(|ended| !ended)
            .map_err(|error| error.to_string()),
            None => Ok(true),
        };
        let live_check = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(check),
            None => Some(check()),
        };
        ctx.bash_background()
            .with_live_scope(stamp, live_check)
            .flatten()
            .unwrap_or(Ok(false))
    })();
    match allowed {
        Ok(true) => Ok(()),
        Ok(false) => Err(crate::protocol::Response::error(
            request_id,
            "run_scope_revoked",
            "the codemode run's scope has ended",
        )),
        Err(error) => Err(crate::protocol::Response::error(
            request_id,
            "database_unavailable",
            error,
        )),
    }
}

/// The tool-provider contract's session-notices capability (contract 2.2).
/// AFT declares it in `role.describe` and in its manifest so a session runner
/// may let AFT's notices start a run on an idle session. The promise is that only
/// a completion may start one: a finished background task is a completion,
/// while long-running reminders and drain nudges are not and never start a
/// run. Pattern-watch matches are not completions either, and AFT offers no
/// asynchronous pattern watches on runner-hosted sessions.
pub(crate) const SESSION_NOTICES: &str = cortexkit_role_tool_provider::SESSION_NOTICES_V1;

pub fn describe() -> Value {
    serde_json::to_value(
        RoleDescribe::new(
            vec![Major {
                version: "tool-provider/v1".into(),
                ops: vec![
                    "role.describe".into(),
                    "tool.catalog".into(),
                    "tool.views".into(),
                    "tool.call".into(),
                    "tool.withdraw".into(),
                    super::call_yield::TOOL_YIELD.into(),
                    cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION.into(),
                    "late_results".into(),
                    "late_results.ack".into(),
                ],
                stability: "alpha".into(),
            }],
            env!("CARGO_PKG_VERSION"),
        )
        .with_capabilities(vec![
            "tool-catalog-confine/v1".into(),
            cortexkit_role_tool_provider::CATALOG_MODEL.into(),
            cortexkit_role_tool_provider::CATALOG_TOOLS.into(),
            "tool-views/v1".into(),
            cortexkit_role_tool_provider::SYSTEM_TEXT_FACTS_V1.into(),
            SESSION_NOTICES.into(),
            super::call_yield::CALL_YIELD.into(),
            cortexkit_role_tool_provider::STOP_SESSION_V1.into(),
            cortexkit_role_tool_provider::HELD_RELEASE_V1.into(),
        ]),
    )
    .expect("the commons role declaration is JSON")
}

// Each tool has explicit tags and result permissions: read and bash prohibit
// replacement of line-addressed output, while powershell permits replacement.
pub const METADATA: &[(&str, &str, bool)] = &[
    ("bash", "shell.exec/v1", true),
    ("powershell", "shell.exec/v1", false),
    ("read", "code.read/v1", true),
    ("write", "code.edit/v1", false),
    ("edit", "code.edit/v1", false),
    ("patch", "code.edit/v1", false),
    ("grep", "code.search/v1", false),
    ("glob", "code.search/v1", false),
    ("search", "code.search/v1", false),
    ("outline", "code.outline/v1", false),
    ("zoom", "code.outline/v1", false),
    ("inspect", "code.diagnostics/v1", false),
    ("callgraph", "code.callgraph/v1", false),
    ("conflicts", "aft:git.conflicts/v1", false),
    ("ast_search", "aft:code.ast_grep/v1", false),
    ("ast_replace", "aft:code.ast_grep/v1", false),
    ("delete", "code.files/v1", false),
    ("move", "code.files/v1", false),
    ("import", "aft:code.imports/v1", false),
    ("safety", "aft:safety/v1", false),
    ("bash_status", "shell.exec/v1", false),
    ("bash_kill", "shell.exec/v1", false),
    ("bash_write", "shell.exec/v1", false),
];

#[cfg(any(test, feature = "test-hooks"))]
pub fn tools(disabled: &[String], powershell_available: bool) -> Vec<CatalogTool> {
    tools_for_session(
        CatalogPreset::Head,
        disabled,
        powershell_available,
        false,
        false,
    )
}

/// The named catalog variants AFT serves. A consumer's plan item names one
/// (`tool.catalog` `preset`); an absent preset defaults from the route's role,
/// falling back to the legacy `Head` catalog. Each preset fixes the tool set, the
/// per-tool descriptions and the system text, so a runner that freezes one
/// answer gets a consistent surface for the role it launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogPreset {
    /// A primary session: every tool, with the wording the catalog always had.
    Head,
    /// A delegated worker: the head tools plus `bash_watch`, worded for a
    /// session that no completion reminder ever wakes.
    Worker,
    /// A read-only session: only the tools that read or search code.
    Reader,
}

impl CatalogPreset {
    pub const ALL: [Self; 3] = [Self::Head, Self::Worker, Self::Reader];

    pub fn name(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Worker => "worker",
            Self::Reader => "reader",
        }
    }

    /// Resolves a requested preset. An unknown one is refused by name, never
    /// guessed; `field` is the request member that named it.
    pub fn parse(field: &str, preset: Option<&str>) -> Result<Self, ErrorBody> {
        match preset {
            None => Ok(Self::Head),
            Some(name) => Self::ALL
                .into_iter()
                .find(|preset| preset.name() == name)
                .ok_or_else(|| {
                    errors::invalid_request(
                        field,
                        format!(
                            "AFT defines no preset {name:?}; its presets are \"head\", \"worker\" and \"reader\""
                        ),
                    )
                }),
        }
    }
}

/// The tools the `reader` preset serves: reading and searching code, nothing
/// that runs a command or changes a file.
pub const READER_TOOLS: &[&str] = &[
    "read",
    "grep",
    "glob",
    "search",
    "outline",
    "zoom",
    "callgraph",
    "inspect",
];

/// The settings a runner head's catalog follows, so it is offered what an
/// OpenCode plugin head on the same settings registers. They are read from the
/// project's resolved configuration when the catalog is fetched, and change
/// nothing in a catalog whose request names no model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadSettings {
    /// `bash.background`: the plugin registers `bash_watch` only while it is on.
    pub background_bash: bool,
    /// `edit_mode: "hashline"`: `edit` takes a hashline patch and `read` mints
    /// the tags it addresses.
    pub hashline: bool,
    /// `bash.rewrite`: rewritten `cat`/`head`/`tail` commands mint hashline
    /// tags too, so the hashline wording names them only while it is on.
    pub bash_rewrite: bool,
}

impl HeadSettings {
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            background_bash: config.experimental_bash_background,
            hashline: config.hashline_enabled,
            bash_rewrite: config.experimental_bash_rewrite,
        }
    }
}

/// Metadata for tools only a non-head preset serves. They are not in the
/// module manifest (the HELLO surface and every legacy consumer stay as they
/// were), so they are listed apart from [`METADATA`].
pub(super) const PRESET_ONLY_METADATA: &[(&str, &str, bool)] =
    &[("bash_watch", "shell.exec/v1", false)];

/// The catalog entries `preset` serves, in manifest order, with a worker-only
/// tool placed after the head tool it accompanies.
///
/// A session that may run commands on the remote runner (`runon`) also sees
/// bash's `runon` argument; no other session does. Likewise only a session
/// whose `revision_reads` is on sees the `ref` argument of read, outline and
/// zoom.
pub fn tools_for_session(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
) -> Vec<CatalogTool> {
    served_tools(preset)
        .iter()
        .filter(|tool| powershell_available || tool.catalog.name != "powershell")
        .filter(|tool| crate::tool_gate::catalog_keeps(&tool.catalog.name, disabled))
        .filter(|tool| {
            tool.catalog.name != "bash_watch" || crate::tool_gate::catalog_keeps("bash", disabled)
        })
        .map(
            |tool| match (&tool.with_runon, runon, &tool.with_ref, revision_reads) {
                (Some(with_runon), true, _, _) => with_runon.clone(),
                (_, _, Some(with_ref), true) => with_ref.clone(),
                _ => tool.catalog.clone(),
            },
        )
        .collect()
}

// Schemas and semantics are embedded in the executable. Host availability and
// disabled-tool policy select from this immutable catalog; they do not change
// its schemas, so neither digests nor validators need request-scoped rebuilding.
pub struct ServedTool {
    pub catalog: CatalogTool,
    /// The same entry with bash's `runon` argument, served only to a session
    /// that may run commands remotely. Admission validates every call against
    /// it, so a call from either kind of session is checked the same way.
    pub with_runon: Option<CatalogTool>,
    /// The same entry with the `ref` (git revision) argument of read, outline
    /// and zoom, served only to a session whose `revision_reads` is on.
    /// Admission validates those calls against it, and the command refuses
    /// `ref` by name when the setting is off.
    pub with_ref: Option<CatalogTool>,
    /// Filled by module preparation, not by catalog discovery. Metadata only
    /// needs schemas and digests; compiling call validators can be much slower.
    validator: OnceLock<jsonschema::Validator>,
}

static SERVED_TOOLS: [OnceLock<Vec<ServedTool>>; 3] = [const { OnceLock::new() }; 3];

fn build_served_tools(preset: CatalogPreset) -> Vec<ServedTool> {
    build_tools(preset)
        .into_iter()
        .map(|(catalog, with_runon, with_ref)| ServedTool {
            catalog,
            with_runon,
            with_ref,
            validator: OnceLock::new(),
        })
        .collect()
}

static ADMISSION_READY: LazyLock<()> = LazyLock::new(|| {
    // Compilation recursively checks JSON Schema's own rules and can need more
    // stack than the host's protocol thread provides. Prepare on a worker before HELLO.
    // Catalog discovery must not wait for this unrelated admission preparation.
    std::thread::Builder::new()
        .name("aft-admission-validators".into())
        .spawn(|| {
            #[cfg(any(test, feature = "test-hooks"))]
            {
                let gate = VALIDATOR_BUILD_GATE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some((reached, release)) = gate {
                    let _ = reached.send(());
                    let _ = release.recv();
                }
            }
            let runner_head = [
                &RUNNER_HEAD_TOOLS.bash_watch,
                &RUNNER_HEAD_TOOLS.hashline_edit,
            ];
            for preset in CatalogPreset::ALL {
                let extras: &[&ServedTool] = if preset == CatalogPreset::Head {
                    &runner_head
                } else {
                    &[]
                };
                for served in served_tools(preset).iter().chain(extras.iter().copied()) {
                    served.validator.get_or_init(|| {
                        let tool = served
                            .with_runon
                            .as_ref()
                            .or(served.with_ref.as_ref())
                            .unwrap_or(&served.catalog);
                        #[cfg(any(test, feature = "test-hooks"))]
                        ADMISSION_WORK.with(|count| {
                            let (catalogs, validators) = count.get();
                            count.set((catalogs, validators + 1));
                        });
                        let validator =
                            jsonschema::validator_for(&versions::validator_schema(tool))
                                .expect("embedded schemas are valid JSON schemas");
                        #[cfg(any(test, feature = "test-hooks"))]
                        VALIDATORS_COMPILED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        validator
                    });
                }
            }
        })
        .expect("spawning the admission-validator builder")
        .join()
        .expect("embedded admission validators build on a worker")
});

/// Prepare immutable call validators before advertising the module's providers.
/// Catalog discovery uses schema snapshots and does not need these validators.
pub fn prepare_admission() {
    LazyLock::force(&ADMISSION_READY);
}

#[cfg(any(test, feature = "test-hooks"))]
pub static VALIDATORS_COMPILED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(test, feature = "test-hooks"))]
type ValidatorBuildGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(any(test, feature = "test-hooks"))]
pub static VALIDATOR_BUILD_GATE: Mutex<Option<ValidatorBuildGate>> = Mutex::new(None);

pub fn served_tools(preset: CatalogPreset) -> &'static [ServedTool] {
    SERVED_TOOLS[match preset {
        CatalogPreset::Head => 0,
        CatalogPreset::Worker => 1,
        CatalogPreset::Reader => 2,
    }]
    .get_or_init(|| build_served_tools(preset))
}

type ServedVariants = (CatalogTool, Option<CatalogTool>, Option<CatalogTool>);

pub fn build_tools(preset: CatalogPreset) -> Vec<ServedVariants> {
    #[cfg(any(test, feature = "test-hooks"))]
    ADMISSION_WORK.with(|count| {
        let (catalogs, validators) = count.get();
        count.set((catalogs + 1, validators));
    });
    let manifest = manifest::build_manifest_for_host(true);
    let mut served: Vec<(String, Value, Option<String>)> = manifest
        .provides
        .into_iter()
        .filter_map(|role| match role {
            subc_protocol::manifest::ProviderRole::ToolProvider { tools, .. } => Some(tools),
            _ => None,
        })
        .flatten()
        // The manifest's descriptions drop references to sibling tools, since a
        // manifest consumer may take any subset; this catalog knows its exact
        // tool set, so it starts from the full text and renders it for that set.
        .map(|tool| {
            let description = manifest::tool_description(&tool.name);
            (tool.name, tool.schema, description)
        })
        .collect();
    match preset {
        CatalogPreset::Head => {}
        CatalogPreset::Worker => {
            for (name, schema, description) in &mut served {
                if let Some((worker_schema, worker_description)) =
                    manifest::preset_tool(preset.name(), name)
                {
                    *schema = worker_schema;
                    *description = worker_description;
                }
            }
            // `bash_watch` waits on the task ids `bash` hands back, so it sits
            // beside `bash_status` and is served only where its own disable
            // key and `bash` both leave it reachable.
            if served.iter().any(|(name, _, _)| name == "bash") {
                let (schema, description) = manifest::preset_tool(preset.name(), "bash_watch")
                    .expect("the worker preset artifact carries bash_watch");
                let at = served
                    .iter()
                    .position(|(name, _, _)| name == "bash_status")
                    .map_or(served.len(), |index| index + 1);
                served.insert(at, ("bash_watch".into(), schema, description));
            }
        }
        CatalogPreset::Reader => {
            served.retain(|(name, _, _)| READER_TOOLS.contains(&name.as_str()));
        }
    }
    served
        .into_iter()
        .map(|(name, schema, description)| {
            let semantics = match name.as_str() {
                "bash" => super::tool_views::BASH_SEMANTICS,
                "bash_watch" if preset == CatalogPreset::Worker => 2,
                _ => 1,
            };
            let entry = |schema: Value, description: Option<String>| {
                let mut entry = catalog_entry(&name, semantics, schema, description);
                // A head's waiting `bash` call can be handed back with
                // `tool.yield`. Workers use held replies when their runner restarts.
                if name == "bash" || (preset == CatalogPreset::Worker && name == "bash_watch") {
                    entry
                        .capabilities
                        .push(super::call_yield::CALL_YIELD_TOOL_TAG.into());
                }
                entry
            };
            let preset_name = (preset != CatalogPreset::Head).then(|| preset.name());
            let with_runon = manifest::remote_tool(preset_name, &name)
                .map(|(schema, description)| entry(schema, description));
            let with_ref = manifest::revision_tool(&name)
                .map(|(schema, description)| entry(schema, description));
            (entry(schema, description), with_runon, with_ref)
        })
        .collect()
}

/// One catalog entry: `schema` without its root description, the call modes
/// and capability tag `name` is served with, and `description`.
fn catalog_entry(
    name: &str,
    semantics: u64,
    mut schema: Value,
    description: Option<String>,
) -> CatalogTool {
    let (_, tag, restrict_replace) = METADATA
        .iter()
        .chain(PRESET_ONLY_METADATA)
        .find(|(known, _, _)| *known == name)
        .expect("every served tool has v1 metadata");
    schema
        .as_object_mut()
        .expect("tool schemas are objects")
        .remove("description");
    let digest = schema_digest(&schema).expect("embedded schema has a structural digest");
    let mut entry =
        CatalogTool::new(name, digest, semantics, schema).with_version(versions::version(name));
    let mut modes = vec![cortexkit_role_tool_provider::CallMode::Classic];
    if name != "bash_watch" {
        modes.push(cortexkit_role_tool_provider::CallMode::Codemode);
    }
    if matches!(
        name,
        "read" | "grep" | "glob" | "search" | "outline" | "zoom" | "callgraph"
    ) {
        modes.push(cortexkit_role_tool_provider::CallMode::Flow);
    }
    entry.modes = Some(modes);
    if !tag.is_empty() {
        entry.capabilities.push((*tag).into());
    }
    entry.description = description;
    if *restrict_replace {
        entry.result_ops = Some(vec!["prepend".into(), "append".into()]);
    }
    if super::fork_call::READ_ONLY_TOOLS.contains(&name) {
        entry = entry.with_read_only();
    }
    entry
}

/// The entries a runner head is served in place of, or beside, the `head`
/// preset's own when its catalog request names a model.
/// Like the preset tables they are fixed at build time, so their digests and
/// validators never need request-scoped rebuilding.
pub struct RunnerHeadTools {
    /// `bash_watch` with the OpenCode plugin's head wording and arguments, less
    /// its async watches, which a catalog caller has no channel to receive.
    pub bash_watch: ServedTool,
    /// The hashline `edit` arm, served when the session's edit mode is
    /// `hashline`. Its description is composed per catalog, because it names
    /// only the tools that catalog serves.
    pub hashline_edit: ServedTool,
}

pub static RUNNER_HEAD_TOOLS: LazyLock<RunnerHeadTools> = LazyLock::new(|| {
    let served = |catalog: CatalogTool| ServedTool {
        catalog,
        with_runon: None,
        with_ref: None,
        validator: OnceLock::new(),
    };
    let (schema, description) = manifest::preset_tool(CatalogPreset::Head.name(), "bash_watch")
        .expect("the head preset artifact carries bash_watch");
    // A head's waiting watch can be handed back with `tool.yield`.
    let mut bash_watch = catalog_entry("bash_watch", 1, schema, description);
    bash_watch
        .capabilities
        .push(super::call_yield::CALL_YIELD_TOOL_TAG.into());
    RunnerHeadTools {
        bash_watch: served(bash_watch),
        hashline_edit: served(catalog_entry(
            "edit",
            1,
            crate::hashline::integration::hashline_edit_schema(),
            None,
        )),
    }
});

#[cfg(any(test, feature = "test-hooks"))]
pub fn catalog(
    body: Value,
    disabled: &[String],
    powershell_available: bool,
) -> Result<Value, ErrorBody> {
    catalog_for_session(
        body,
        disabled,
        powershell_available,
        false,
        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
    )
}

// A 1,800,006 ms bash_watch execution lost its reply to Broca's 1,830 s
// transport timeout: the old 30 s allowance did not cover dispatch and delivery
// delay outside AFT's execution clock. Declare four minutes beyond the wait so
// the reply-budget safety reserve preserves a full default 30-minute wait.
// This extends the caller's reply window, never the command's hard timeout.
pub(crate) use crate::blocking_wait::WORKER_REPLY_MARGIN_MS;
const MAX_DECLARED_REPLY_MS: u64 = 86_400_000;

/// Render a catalog directly from arguments for catalog conformance fixtures.
#[cfg(any(test, feature = "test-hooks"))]
pub(super) fn catalog_for_session(
    body: Value,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    worker_wait_max_ms: u64,
) -> Result<Value, ErrorBody> {
    catalog_for_session_with(
        body,
        disabled,
        powershell_available,
        runon,
        worker_wait_max_ms,
        HeadSettings::UNCONFIGURED,
    )
}

/// [`catalog_for_session`] for a project whose settings are `head`.
#[cfg(any(test, feature = "test-hooks"))]
pub fn catalog_for_session_with(
    body: Value,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    worker_wait_max_ms: u64,
    head: HeadSettings,
) -> Result<Value, ErrorBody> {
    let (request, preset) = validate_catalog_request(body)?;
    catalog_for_route(
        request,
        preset,
        disabled,
        powershell_available,
        (runon, false),
        worker_wait_max_ms,
        false,
        head,
    )
    .map(|rendered| rendered.answer)
}

#[cfg(any(test, feature = "test-hooks"))]
impl HeadSettings {
    /// What a project with no AFT configuration resolves to: background bash
    /// and bash rewriting on, the default edit mode.
    pub const UNCONFIGURED: Self = Self {
        background_bash: true,
        hashline: false,
        bash_rewrite: true,
    };
}

pub fn validate_catalog_request(body: Value) -> Result<(CatalogRequest, CatalogPreset), ErrorBody> {
    validate_catalog_request_with_default(body, CatalogPreset::Head)
}

pub fn validate_catalog_request_with_default(
    mut body: Value,
    default: CatalogPreset,
) -> Result<(CatalogRequest, CatalogPreset), ErrorBody> {
    // Decode facts separately so malformed values name the contract's `facts`
    // field rather than the generic catalog arguments field.
    let facts = body
        .as_object_mut()
        .and_then(|body| body.remove("facts"))
        .map(serde_json::from_value::<SystemTextFacts>)
        .transpose()
        .map_err(|e| errors::invalid_request("facts", e.to_string()))?;
    let mut request: CatalogRequest = serde_json::from_value(body)
        .map_err(|e| errors::invalid_request("arguments", e.to_string()))?;
    request.facts = facts;
    cortexkit_role_tool_provider::catalog::check_notice_templates_request(
        &request,
        &[cortexkit_role_tool_provider::SESSION_NOTICES_V1.to_owned()],
    )?;
    // The tool-provider contract reads a system-text item's preset as
    // optional, where a missing preset asks for the provider's default text.
    // AFT does not offer default text (its manifest does not declare
    // system-text-default/v1), so it keeps refusing such an item with the
    // error the contract's decoder gave while the preset was required. That
    // decoder refused it before any other check ran, so this check runs first.
    if request
        .system_text
        .as_ref()
        .is_some_and(|item| item.preset.is_none())
    {
        return Err(errors::invalid_request(
            "arguments",
            "missing field `preset`",
        ));
    }
    let preset = match request.preset.as_deref() {
        Some(preset) => CatalogPreset::parse("preset", Some(preset))?,
        None => default,
    };
    check_model_param(&request.params)?;
    if let Some(key) = request
        .params
        .keys()
        .find(|key| !matches!(key.as_str(), "model" | "tools"))
    {
        return Err(errors::invalid_request(
            &format!("params.{key}"),
            "unsupported catalog parameter",
        ));
    }
    if let Some(item) = &request.system_text {
        // Checked above: a system-text item without a preset never gets here.
        let text_preset = item.preset.as_deref().unwrap_or_default();
        if text_preset != "broca" && text_preset != preset.name() {
            return Err(errors::invalid_request(
                "system_text.preset",
                format!(
                    "AFT serves the {:?} system text beside the {:?} catalog preset, or the legacy \"broca\" text; this request asked for {:?}",
                    preset.name(), preset.name(), text_preset
                ),
            ));
        }
        for (key, value) in &item.params {
            if key != "worker" || !value.is_boolean() || text_preset != "broca" {
                return Err(errors::invalid_request(
                    &format!("system_text.params.{key}"),
                    "unsupported system-text parameter",
                ));
            }
        }
    }
    Ok((request, preset))
}

#[cfg(test)]
thread_local! {
    pub(super) static CATALOG_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Render validated arguments under the session's resolved remote policy and
/// blocking wait limit. Only remotely enabled sessions see bash's `runon`
/// argument, and only sessions with `revision_reads` on see `ref`. A runner
/// head's catalog follows the settings of a default configuration here; a
/// project route renders with its own through [`catalog_for_route`].
pub(super) fn catalog_for_request(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    worker_wait_max_ms: u64,
) -> Result<Value, ErrorBody> {
    catalog_for_route(
        request,
        preset,
        disabled,
        powershell_available,
        (runon, revision_reads),
        worker_wait_max_ms,
        false,
        HeadSettings::from_config(&crate::config::Config::default()),
    )
    .map(|rendered| rendered.answer)
}

#[cfg(test)]
pub(super) fn catalog_for_confined_request(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    worker_wait_max_ms: u64,
) -> Result<Value, ErrorBody> {
    catalog_for_route(
        request,
        preset,
        disabled,
        powershell_available,
        (runon, revision_reads),
        worker_wait_max_ms,
        true,
        HeadSettings::from_config(&crate::config::Config::default()),
    )
    .map(|rendered| rendered.answer)
}

pub struct RenderedCatalog {
    pub answer: Value,
    pub registration: Option<RegistrationRequest>,
    pub bash_in_catalog: bool,
}

/// Render a project route's catalog under that project's `head` settings,
/// confined to the project root when `confined`. For a runner head the reply
/// also carries the hashline registration its edit and read tools need (see
/// [`record_runner_head_edit_mode`]); any other catalog carries `None`.
pub fn catalog_for_route(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    offers: (bool, bool),
    worker_wait_max_ms: u64,
    confined: bool,
    head: HeadSettings,
) -> Result<RenderedCatalog, ErrorBody> {
    render_catalog(
        request,
        preset,
        disabled,
        powershell_available,
        offers,
        worker_wait_max_ms,
        RenderOptions {
            confined,
            rich_ui: false,
            head,
        },
    )
}

pub(super) fn catalog_for_rich_ui_request(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    revision_reads: bool,
    worker_wait_max_ms: u64,
    confined: bool,
    head: HeadSettings,
) -> Result<Value, ErrorBody> {
    render_catalog(
        request,
        preset,
        disabled,
        false,
        (false, revision_reads),
        worker_wait_max_ms,
        RenderOptions {
            confined,
            rich_ui: true,
            head,
        },
    )
    .map(|rendered| rendered.answer)
}

/// How a generated description spells a reference to another AFT tool. The
/// catalog descriptions are generated from the OpenCode plugin's tools, which
/// that plugin registers as `aft_<name>`; a catalog serves them as `<name>`
/// (or `aft_outline` on a confined route), and may leave some out.
const TOOL_REFERENCE_PREFIX: &str = "aft_";

/// The phrases a description uses to name a tool by its bare name, as
/// (text before the name, text after it): "the `edit` tool", "the grep tool",
/// "use `read` for that". A bare name anywhere else is not a tool reference:
/// `callgraph` is also one of zoom's arguments, and "read" and "edit" are
/// ordinary words.
pub const BARE_TOOL_REFERENCE_FORMS: [(&str, &str); 4] = [
    ("the `", "` tool"),
    ("the ", " tool"),
    ("use `", "`"),
    ("Use `", "`"),
];

/// Rewrites every served description for the tool set this catalog serves.
/// A reference to a served tool takes the name the tool is served under. A
/// reference to a tool this catalog does not serve (the preset leaves it out,
/// or the session disabled it) is removed together with the smallest stretch
/// of text that still reads on its own without it: a parenthetical, then a
/// `;` clause, then a sentence, then the whole line. A model must never be
/// steered to a tool it was not offered, or by a name it cannot call.
fn render_tool_references(tools: &mut [CatalogTool]) {
    let served: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    for tool in tools {
        if let Some(description) = tool.description.as_mut() {
            *description = if tool.name == "bash" {
                manifest::render_bash_description(description, &served)
            } else {
                resolve_tool_references(description, &served)
            };
        }
    }
}

/// One reference to an AFT tool: the byte range of its name in the text.
pub struct ToolReference {
    pub start: usize,
    pub end: usize,
    /// The name the tool is served under, or `None` when this catalog does
    /// not serve it.
    served: Option<String>,
}

/// Whether `at` is at the start of `text` or follows a character other than
/// an ASCII letter, digit or underscore.
fn starts_word(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
}

/// Every reference in `text` to a tool AFT defines, in text order: an
/// `aft_<name>` spelling, or a bare name in one of
/// [`BARE_TOOL_REFERENCE_FORMS`]. `aft_` followed by any other name is
/// ordinary text and is left alone.
pub fn tool_references(text: &str, served: &[String]) -> Vec<ToolReference> {
    let mut found = Vec::new();
    for (name, _, _) in METADATA.iter().chain(PRESET_ONLY_METADATA) {
        for (before, after) in BARE_TOOL_REFERENCE_FORMS {
            for (at, _) in text.match_indices(&format!("{before}{name}{after}")) {
                if !starts_word(text, at) {
                    continue;
                }
                let start = at + before.len();
                found.push(ToolReference {
                    start,
                    end: start + name.len(),
                    served: served
                        .iter()
                        .find(|served| {
                            served.as_str() == *name
                                || served.strip_prefix(TOOL_REFERENCE_PREFIX) == Some(*name)
                                || same_tool(served, name)
                        })
                        .cloned(),
                });
            }
        }
    }
    for (start, _) in text.match_indices(TOOL_REFERENCE_PREFIX) {
        if !starts_word(text, start) {
            continue;
        }
        let name_start = start + TOOL_REFERENCE_PREFIX.len();
        let end = text[name_start..]
            .find(|c: char| !(c.is_ascii_lowercase() || c == '_'))
            .map_or(text.len(), |len| name_start + len);
        let name = &text[name_start..end];
        if !METADATA
            .iter()
            .chain(PRESET_ONLY_METADATA)
            .any(|(known, _, _)| *known == name)
        {
            continue;
        }
        let spelled = &text[start..end];
        found.push(ToolReference {
            start,
            end,
            served: served
                .iter()
                .find(|served| {
                    served.as_str() == name || served.as_str() == spelled || same_tool(served, name)
                })
                .cloned(),
        });
    }
    found.sort_by_key(|reference| reference.start);
    found
}

/// Whether the served name `served` is the catalog tool `bare` under the name
/// the plugins register it as (`ast_grep_search` for `ast_search`).
pub fn same_tool(served: &str, bare: &str) -> bool {
    runner_tool_name(bare) == served
}

pub fn runner_tool_name(name: &str) -> &str {
    // The configuration key still names OpenCode 1's slot.
    if name == "patch" {
        return name;
    }
    crate::tool_gate::canonical_tool_name(name).unwrap_or(name)
}

fn names_absent_tool(text: &str, served: &[String]) -> bool {
    tool_references(text, served)
        .iter()
        .any(|reference| reference.served.is_none())
}

/// [`render_tool_references`] for one description.
pub fn resolve_tool_references(text: &str, served: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    // Whether the line before was removed whole; a blank line right after it
    // goes too when the text already ends in a blank line (or is still empty),
    // so removing a paragraph leaves one paragraph break, not two.
    let mut after_removed_line = false;
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        if after_removed_line && body.trim().is_empty() && (out.is_empty() || out.ends_with("\n\n"))
        {
            continue;
        }
        after_removed_line = false;
        if !names_absent_tool(body, served) {
            out.push_str(&rename_served_tools(body, served));
            out.push_str(newline);
            continue;
        }
        let kept = drop_absent_sentences(body, served);
        let kept = kept.trim_end();
        // A line left with only its indentation or list marker goes whole.
        if kept
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '*' | '•'))
            .is_empty()
        {
            after_removed_line = true;
            continue;
        }
        out.push_str(&rename_served_tools(kept, served));
        out.push_str(newline);
    }
    // A removed last line leaves the line break (or blank line) before it.
    if after_removed_line {
        let kept = out.trim_end_matches('\n').len();
        out.truncate(kept);
        if text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// `line` without the sentences, clauses or parentheticals that name a tool
/// this catalog does not serve. A sentence ends at ". ".
fn drop_absent_sentences(line: &str, served: &[String]) -> String {
    let mut sentences = Vec::new();
    let mut start = 0;
    for (at, separator) in line.match_indices(". ") {
        sentences.push(&line[start..at + separator.len()]);
        start = at + separator.len();
    }
    if start < line.len() {
        sentences.push(&line[start..]);
    }
    let mut out = String::with_capacity(line.len());
    for sentence in sentences {
        if !names_absent_tool(sentence, served) {
            out.push_str(sentence);
            continue;
        }
        let sentence = drop_absent_parentheticals(sentence, served);
        let sentence = drop_absent_dash_lead(&sentence, served);
        if !names_absent_tool(&sentence, served) {
            out.push_str(&sentence);
        } else if let Some(kept) = drop_absent_clauses(&sentence, served) {
            out.push_str(&kept);
        }
    }
    out
}

/// `sentence` without its lead when only the part before its first " — "
/// names an absent tool: "To overwrite a file, use the `write` tool — `edit`
/// requires an explicit mode." keeps what follows the dash. An absent tool
/// after the dash removes nothing here, because the lead may depend on it
/// ("STOP — use the grep tool instead.").
fn drop_absent_dash_lead(sentence: &str, served: &[String]) -> String {
    let Some(at) = sentence.find(" — ") else {
        return sentence.to_string();
    };
    let (lead, tail) = (&sentence[..at], &sentence[at + " — ".len()..]);
    if !names_absent_tool(lead, served) || names_absent_tool(tail, served) {
        return sentence.to_string();
    }
    let indent = &lead[..lead.len() - lead.trim_start().len()];
    let mut tail = tail.to_string();
    if let Some(first) = tail.chars().next() {
        if first.is_ascii_lowercase() && !tail.starts_with(TOOL_REFERENCE_PREFIX) {
            tail.replace_range(..1, &first.to_ascii_uppercase().to_string());
        }
    }
    format!("{indent}{tail}")
}

/// `sentence` without each parenthetical that names an absent tool, and the
/// space before it.
fn drop_absent_parentheticals(sentence: &str, served: &[String]) -> String {
    let mut sentence = sentence.to_string();
    loop {
        let Some(reference) = tool_references(&sentence, served)
            .into_iter()
            .find(|reference| reference.served.is_none())
        else {
            return sentence;
        };
        let open = sentence[..reference.start].rfind('(');
        let close = sentence[reference.end..]
            .find(')')
            .map(|at| reference.end + at);
        let (Some(open), Some(close)) = (open, close) else {
            return sentence;
        };
        if sentence[open..reference.start].contains(')')
            || sentence[reference.end..close].contains('(')
        {
            return sentence;
        }
        let from = if sentence[..open].ends_with(' ') {
            open - 1
        } else {
            open
        };
        sentence.replace_range(from..=close, "");
    }
}

/// `sentence` without its `;` clauses that name an absent tool, keeping the
/// sentence's own ending; `None` when no clause is left.
fn drop_absent_clauses(sentence: &str, served: &[String]) -> Option<String> {
    let body = sentence.trim_end_matches(['.', ' ']);
    let ending = &sentence[body.len()..];
    let indent = &body[..body.len() - body.trim_start().len()];
    let clauses: Vec<&str> = body.trim_start().split("; ").collect();
    let kept: Vec<&str> = clauses
        .iter()
        .copied()
        .filter(|clause| !names_absent_tool(clause, served))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let mut joined = kept.join("; ");
    // The sentence now starts at what was a later clause. Capitalize it,
    // unless it starts with a tool name, which keeps its own spelling.
    if names_absent_tool(clauses[0], served) && !joined.starts_with(TOOL_REFERENCE_PREFIX) {
        if let Some(first) = joined.chars().next() {
            if first.is_ascii_lowercase() {
                joined.replace_range(..1, &first.to_ascii_uppercase().to_string());
            }
        }
    }
    Some(format!("{indent}{joined}{ending}"))
}

/// `text` with each reference to a served tool spelled as it is served.
fn rename_served_tools(text: &str, served: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for reference in tool_references(text, served) {
        if let Some(name) = reference.served {
            let before = &text[copied..reference.start];
            // "an aft_safety checkpoint" becomes "a safety checkpoint".
            let article = before
                .strip_suffix("an ")
                .or_else(|| before.strip_suffix("An "))
                .filter(|rest| rest.is_empty() || rest.ends_with(' '));
            match article {
                Some(rest) if !name.starts_with(['a', 'e', 'i', 'o', 'u']) => {
                    out.push_str(rest);
                    out.push_str(&before[rest.len()..rest.len() + 1]);
                    out.push(' ');
                }
                _ => out.push_str(before),
            }
            out.push_str(&name);
            copied = reference.end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

#[derive(Clone, Copy)]
struct RenderOptions {
    confined: bool,
    rich_ui: bool,
    /// What a runner head's catalog follows; unused for every other catalog.
    head: HeadSettings,
}

/// Whether a model gets `patch` in place of `edit` and `write`.
///
/// This is the rule OpenCode's host uses to choose its edit tools (`usePatch`
/// in OpenCode's `packages/opencode/src/tool/registry.ts`): the model id
/// contains `gpt-` and contains neither `oss` nor `gpt-4`. It is applied here
/// without regard to case, so a runner head and an OpenCode head on the same
/// model are offered the same edit tools.
pub fn model_uses_patch(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.contains("gpt-") && !id.contains("oss") && !id.contains("gpt-4")
}

/// The model id a catalog request names in `params.model`, whose shape
/// [`validate_catalog_request`] has already checked.
fn requested_model_id(request: &CatalogRequest) -> Option<&str> {
    request.params.get("model")?.get("model")?.as_str()
}

/// A catalog with a model offers only one editing family. A model-less
/// catalog keeps both families so older callers can still choose either one.
fn model_keeps(name: &str, uses_patch: bool) -> bool {
    match name {
        "patch" => uses_patch,
        "edit" | "write" => !uses_patch,
        _ => true,
    }
}

/// The hashline rule naming which calls mint the tags a patch addresses, worded
/// as the OpenCode plugin words it (`hashlineTagSourceSentence` in
/// `packages/opencode-plugin/src/hashline-tag-sources.ts`): the bash rewrite
/// path only while bash rewrites `cat`/`head`/`tail`, and each navigation tool
/// that looks like a tag source only when `serves` names it as served.
pub fn hashline_tag_source_sentence(bash_rewrites: bool, serves: impl Fn(&str) -> bool) -> String {
    let rewrites = if bash_rewrites {
        " (and accepted AFT `cat`/`head`/`tail` rewrites)"
    } else {
        ""
    };
    let mut look_alikes: Vec<String> = ["aft_zoom", "aft_outline"]
        .into_iter()
        .filter(|name| serves(*name))
        .chain(["grep"])
        .chain(serves("aft_search").then_some("aft_search"))
        .map(|name| format!("`{name}`"))
        .collect();
    look_alikes.push("conflict snippets".into());
    let list = match look_alikes.split_last() {
        Some((last, rest)) if rest.len() >= 2 => format!("{}, and {last}", rest.join(", ")),
        _ => look_alikes.join(" and "),
    };
    format!(
        "Only `read`{rewrites} mint hashline tags. {list} do not. After navigation, call `read` on every file and range the patch addresses."
    )
}

/// The hashline `edit` description with `sentence` as its last rule: the patch
/// grammar of AFT's hashline integration, then which calls mint tags.
pub fn hashline_edit_description(sentence: &str) -> String {
    let (grammar, _) = crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION
        .rsplit_once("\n- ")
        .expect("the hashline description ends with its tag-source rule");
    format!("{grammar}\n- {sentence}")
}

/// `offers` is the session's (`runon`, `revision_reads`) pair: which
/// enabled-only arguments its catalog carries. A runner head's catalog also
/// returns the hashline registration that matches its edit tool.
fn render_catalog(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    offers: (bool, bool),
    worker_wait_max_ms: u64,
    options: RenderOptions,
) -> Result<RenderedCatalog, ErrorBody> {
    let digest_only = request.digest_only == Some(true);
    let (answer, registration) = render_catalog_answer(
        request,
        preset,
        disabled,
        powershell_available,
        offers,
        worker_wait_max_ms,
        options,
    )?;
    let bash_in_catalog = answer.tools.iter().any(|tool| tool.name == "bash");
    let answer = if digest_only {
        json!({"generation": answer.generation, "catalog_digest": answer.catalog_digest})
    } else {
        serde_json::to_value(answer).expect("catalog is JSON")
    };
    Ok(RenderedCatalog {
        answer,
        registration,
        bash_in_catalog,
    })
}

fn render_catalog_answer(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    offers: (bool, bool),
    worker_wait_max_ms: u64,
    options: RenderOptions,
) -> Result<(CatalogAnswer, Option<RegistrationRequest>), ErrorBody> {
    #[cfg(test)]
    CATALOG_RENDERS.set(CATALOG_RENDERS.get() + 1);
    let (runon, revision_reads) = offers;
    let mut answer = CatalogAnswer::new("", "").with_tools(tools_for_session(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
    ));
    let model = requested_model_id(&request);
    if let Some(model) = model {
        let uses_patch = model_uses_patch(model);
        answer
            .tools
            .retain(|tool| model_keeps(&tool.name, uses_patch));
    }
    // Only model-aware heads follow OpenCode's naming and shell/edit settings.
    let runner_head = model.filter(|_| preset == CatalogPreset::Head);
    if runner_head.is_some() {
        // As in the worker preset, `bash_watch` waits on the task ids `bash`
        // hands back, so it sits beside `bash_status` and is served only where
        // its own disable key and `bash` both leave it reachable.
        if options.head.background_bash
            && answer.tools.iter().any(|tool| tool.name == "bash")
            && crate::tool_gate::catalog_keeps("bash_watch", disabled)
        {
            let at = answer
                .tools
                .iter()
                .position(|tool| tool.name == "bash_status")
                .map_or(answer.tools.len(), |index| index + 1);
            answer
                .tools
                .insert(at, RUNNER_HEAD_TOOLS.bash_watch.catalog.clone());
        }
    }
    if request.preset.is_none() {
        answer = answer.with_presets(CatalogPreset::ALL.map(CatalogPreset::name));
    }
    if options.rich_ui {
        // Head catalogs normally omit the worker-only watch tool. A UI may
        // observe an existing task without gaining permission to start one.
        if preset == CatalogPreset::Head
            && !answer.tools.iter().any(|tool| tool.name == "bash_watch")
        {
            answer.tools.extend(
                tools_for_session(
                    CatalogPreset::Worker,
                    disabled,
                    false,
                    false,
                    revision_reads,
                )
                .into_iter()
                .filter(|tool| tool.name == "bash_watch"),
            );
        }
        answer
            .tools
            .retain(|tool| super::carrier_read_only::allowed(&tool.name));
        for tool in &mut answer.tools {
            let name = runner_tool_name(&tool.name);
            if name != tool.name {
                tool.name = name.into();
            }
        }
    }
    if options.confined {
        answer.tools.retain(|tool| {
            matches!(
                tool.name.as_str(),
                "read" | "grep" | "glob" | "outline" | "aft_outline"
            )
        });
        for tool in &mut answer.tools {
            if tool.name == "outline" {
                tool.name = "aft_outline".into();
            }
        }
    }
    // A runner head's edit mode follows the same rule as a plugin session's:
    // hashline edits need the configured mode, an `edit` to take the patch
    // and a tagged `read` to mint the tags it addresses.
    let registration = runner_head.map(|_| RegistrationRequest {
        configured_enabled: options.head.hashline,
        edit_slot_survives: answer.tools.iter().any(|tool| tool.name == "edit"),
        read_slot_survives: answer.tools.iter().any(|tool| tool.name == "read"),
    });
    let hashline_tags = registration
        .filter(|registration| registration.effective())
        .map(|_| {
            let serves = |plugin_name: &str| {
                answer.tools.iter().any(|tool| {
                    crate::tool_gate::canonical_tool_name(&tool.name) == Some(plugin_name)
                })
            };
            hashline_tag_source_sentence(serves("bash") && options.head.bash_rewrite, serves)
        });
    if let Some(sentence) = &hashline_tags {
        for tool in &mut answer.tools {
            if tool.name == "edit" {
                *tool = RUNNER_HEAD_TOOLS.hashline_edit.catalog.clone();
                tool.description = Some(hashline_edit_description(sentence));
            }
        }
    }
    if runner_head.is_some() {
        for tool in &mut answer.tools {
            let name = runner_tool_name(&tool.name);
            if name != tool.name {
                tool.name = name.into();
            }
        }
    }
    versions::prepare_catalog(&mut answer.tools);
    for tool in &mut answer.tools {
        tool.remote = super::remote_calls::catalog_serves_remotely(preset, tool);
    }
    // Rewrite references against the full preset so narrowing returns the
    // same entries as the full catalog.
    render_tool_references(&mut answer.tools);
    declare_result_format(&mut answer.tools, super::result_body::DECLARE_RESULT_FORMAT);
    // Every preset can settle a keyed call after its reply (a held shell
    // call, or a scoped call whose end was never observed), so every catalog
    // declares the session capability that lets a custodian pull those
    // results.
    answer
        .capabilities
        .insert(session_capabilities::LATE_RESULTS.into(), json!(true));
    if matches!(preset, CatalogPreset::Head | CatalogPreset::Worker) {
        match worker_wait_max_ms.checked_add(WORKER_REPLY_MARGIN_MS)
            .filter(|max_ms| *max_ms <= MAX_DECLARED_REPLY_MS)
        {
            Some(max_ms) => {
                for tool in &mut answer.tools {
                    if matches!(tool.name.as_str(), "bash" | "bash_watch") {
                        tool.reply = Some(Reply::new(max_ms));
                    }
                }
            }
            None => log::info!(
                "{} catalog: bash.worker_wait_max_ms={worker_wait_max_ms}; reply omitted because the cap plus {WORKER_REPLY_MARGIN_MS}ms margin exceeds the 24-hour tool-provider deadline maximum", preset.name()
            ),
        }
    }
    // Select by the final names, after model and route choices. Preserve the
    // full catalog's entries and call registration; only discovery is narrowed.
    let mut text_hashline_tags = hashline_tags.as_deref();
    if request.params.contains_key("tools") {
        let selected = select_tools(&request.params, &answer.tools)?;
        if selected.len() != answer.tools.len() {
            // The full catalog's guidance for editing with hashline tags can
            // refer to tools omitted from this reply.
            text_hashline_tags = None;
        }
        answer.tools = selected.into_iter().cloned().collect();
    }
    let composition = request.composition.as_ref().map(|composition| {
        composition_digest(&Value::Object(composition.clone())).expect("composition is JSON")
    });
    if request.notice_templates == Some(true) {
        answer.notice_templates = Some(
            crate::subc::runner_notices::notice_templates::templates(preset.name())
                .iter()
                .map(|template| serde_json::to_value(template).expect("notice template is JSON"))
                .collect(),
        );
    }
    answer.composition_digest = composition.clone();
    if let Some(item) = request.system_text {
        // The request was validated before policy persistence; rendering must
        // not introduce a refusal after the routing settings have been frozen.
        let worker = item
            .params
            .get("worker")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let names: Vec<_> = answer.tools.iter().map(|tool| tool.name.as_str()).collect();
        // A runner head is told about each tool by the name it is served
        // under (`aft_search`), like an OpenCode head.
        let served = |bare: &str| {
            names
                .iter()
                .find(|name| **name == bare || same_tool(name, bare))
                .map(|name| name.to_string())
        };
        let text = guidance::render(
            preset,
            request.facts.as_ref(),
            &served,
            worker,
            text_hashline_tags,
        );
        // The item digest is the SHA-256 hex of the exact UTF-8 text returned,
        // so a runner can check the text against it from this reply alone. The
        // protocol crate owns that definition; the preflight digest reuses it
        // because the text is the only input that changes the rendered item.
        let digest = system_text_digest(&text);
        let mut rendered = SystemTextAnswer::new(&digest, &digest)
            .with_text(text)
            // The text is composed for exactly the tools served in this reply;
            // naming them lets a runner refuse the text beside another tool set.
            .with_tool_names(names.iter().copied());
        rendered.composition_digest = composition;
        answer.system_text = Some(rendered);
    }
    let digest = catalog_content_digest(
        serde_json::to_value(&answer).expect("catalog is JSON"),
        preset,
    );
    answer.generation = digest.clone();
    answer.catalog_digest = digest;
    Ok((answer, registration))
}

pub fn catalog_content_digest(mut content: Value, preset: CatalogPreset) -> String {
    // Exclude generation and catalog_digest to avoid hashing the digest itself.
    content.as_object_mut().unwrap().remove("generation");
    content.as_object_mut().unwrap().remove("catalog_digest");
    // The preset is part of the fingerprint, so two presets can never share a
    // generation even if their content one day coincides. `head` adds
    // nothing: the preset-less answer serves head's tools, but its discovery
    // list is additional content and participates in the fingerprint above.
    if preset != CatalogPreset::Head {
        content
            .as_object_mut()
            .unwrap()
            .insert("preset".into(), json!(preset.name()));
    }
    composition_digest(&content).expect("catalog has canonical bytes")
}

pub(super) fn declare_result_format(tools: &mut [CatalogTool], enabled: bool) {
    if enabled {
        for tool in tools {
            tool.result_format = Some(super::result_body::RESULT_FORMAT.to_string().into());
        }
    }
}

/// Admit a v1 `tool.call` before anything runs, and resolve the role it runs
/// under. The refusals follow the contract's order: the call's own shape,
/// then whether the tool is served, disabled or unavailable, and only then
/// what this route may do with it.
///
/// A plain call needs no scope stamp: the contract runs plain calls on an
/// unscoped route, and the safety boundary is the bind's trust class (shell
/// tools need an admitted principal) together with the bound session.
///
/// The role comes from the call's preset ([`resolve_caller_role`]). A call
/// that names the `reader` preset is refused any tool outside that preset, by
/// name; every other role may call any tool the catalog serves.
pub(super) fn admit_call_mode(
    name: &str,
    mode: &cortexkit_role_tool_provider::CallMode,
) -> Result<(), ErrorBody> {
    if native_completion_ack(name) {
        return Ok(());
    }
    use cortexkit_role_tool_provider::{catalog::serves_call_mode, CallMode};
    let tool = served_tools(CatalogPreset::Head)
        .iter()
        .find(|tool| tool.catalog.name == name)
        .or_else(|| {
            served_tools(CatalogPreset::Worker)
                .iter()
                .find(|tool| tool.catalog.name == name)
        });
    if tool.is_some_and(|tool| serves_call_mode(&tool.catalog, mode))
        || (*mode == CallMode::Classic && tool.is_none())
    {
        return Ok(());
    }
    let mut error = ErrorBody::new(
        cortexkit_role_tool_provider::errors::CALL_MODE_UNSUPPORTED,
        "tool does not serve the bind's call mode",
    );
    error.detail = Some(json!({"tool":name, "mode":mode}));
    Err(error)
}

pub(super) fn admit_pinned_mode(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    mode: &cortexkit_role_tool_provider::CallMode,
) -> Result<(), ErrorBody> {
    // Status supported classic and codemode, but was never a flow tool.
    if *mode == cortexkit_role_tool_provider::CallMode::Codemode
        && versions::accepts_retired_status_pin(call)
    {
        return Ok(());
    }
    admit_call_mode(&call.name, mode)
}

/// [`admit_for_session`] for a route whose catalog can only have served the
/// standard `edit`, which takes find-and-replace and symbol arguments rather
/// than a hashline patch.
#[cfg(any(test, feature = "test-hooks"))]
pub fn admit(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    scoped_route: bool,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
) -> Result<CallerRole, ErrorBody> {
    admit_for_session(
        call,
        scoped_route,
        disabled,
        powershell_available,
        session,
        trusted,
        false,
    )
}

/// Admit a v1 `tool.call` and resolve the role it runs under. `hashline_route`
/// says whether the route's head catalog may have served the hashline `edit`
/// (it has a [`head_catalog_key`]); a head's `edit` call is then checked
/// against the arm its arguments take (see [`admit_arguments_for`]).
pub(super) fn admit_for_session(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    scoped_route: bool,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    hashline_route: bool,
) -> Result<CallerRole, ErrorBody> {
    check_versioned_call(call)?;
    let role = resolve_caller_role(
        call.preset.as_deref(),
        scoped_route && !native_completion_ack(&call.name),
        false,
    )?;
    admit_as(
        call,
        disabled,
        powershell_available,
        session,
        trusted,
        role,
        hashline_route,
    )?;
    Ok(role)
}

pub const SCOPED_PRESET_REFUSAL_WINDOW: Duration = Duration::from_secs(60);
pub const SCOPED_PRESET_REFUSAL_STATE_LIMIT: usize = 256;

#[derive(Default)]
pub struct RefusalLogState {
    pub last_logged_at: Option<Instant>,
    pub suppressed: u64,
}

pub static SCOPED_PRESET_REFUSALS: LazyLock<Mutex<HashMap<(String, String), RefusalLogState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(feature = "test-hooks")]
pub static SCOPED_PRESET_REFUSAL_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Admit a provider call with the route identity available for refusal diagnostics.
pub(super) fn admit_on_route(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    scoped_route: bool,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    root: &Path,
    channel: u16,
    hashline_route: bool,
) -> Result<CallerRole, ErrorBody> {
    admit_on_route_at(
        call,
        scoped_route,
        disabled,
        powershell_available,
        session,
        trusted,
        root,
        channel,
        Instant::now(),
        hashline_route,
    )
}

pub fn admit_on_route_at(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    scoped_route: bool,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    root: &Path,
    channel: u16,
    now: Instant,
    hashline_route: bool,
) -> Result<CallerRole, ErrorBody> {
    let result = admit_for_session(
        call,
        scoped_route,
        disabled,
        powershell_available,
        session,
        trusted,
        hashline_route,
    );
    if scoped_route
        && call.preset.is_none()
        && result
            .as_ref()
            .err()
            .is_some_and(|error| errors::invalid_request_field(error) == Some("preset"))
    {
        log_scoped_preset_refusal_at(session, root, channel, &call.name, now);
    }
    result
}

/// Log a scoped route's missing-preset refusal, keeping repeated broken calls quiet.
pub(super) fn log_scoped_preset_refusal(session: &str, root: &Path, channel: u16, tool: &str) {
    log_scoped_preset_refusal_at(session, root, channel, tool, Instant::now());
}

pub fn log_scoped_preset_refusal_at(
    session: &str,
    root: &Path,
    channel: u16,
    tool: &str,
    now: Instant,
) {
    let root = root.display().to_string();
    let key = (session.to_string(), root.clone());
    let (should_log, suppressed) = {
        let Ok(mut refusals) = SCOPED_PRESET_REFUSALS.lock() else {
            return;
        };
        if !refusals.contains_key(&key) && refusals.len() >= SCOPED_PRESET_REFUSAL_STATE_LIMIT {
            refusals.retain(|_, state| {
                state.last_logged_at.is_some_and(|last| {
                    now.checked_duration_since(last)
                        .is_some_and(|elapsed| elapsed < SCOPED_PRESET_REFUSAL_WINDOW)
                })
            });
            while refusals.len() >= SCOPED_PRESET_REFUSAL_STATE_LIMIT {
                let oldest = refusals
                    .iter()
                    .min_by_key(|(_, state)| state.last_logged_at)
                    .map(|(key, _)| key.clone());
                let Some(oldest) = oldest else {
                    break;
                };
                refusals.remove(&oldest);
            }
        }
        let state = refusals.entry(key).or_default();
        let elapsed = state
            .last_logged_at
            .and_then(|last| now.checked_duration_since(last))
            .unwrap_or_default();
        if state.last_logged_at.is_some() && elapsed < SCOPED_PRESET_REFUSAL_WINDOW {
            state.suppressed = state.suppressed.saturating_add(1);
            (false, 0)
        } else {
            let suppressed = std::mem::take(&mut state.suppressed);
            state.last_logged_at = Some(now);
            (true, suppressed)
        }
    };
    if !should_log {
        return;
    }
    if suppressed > 0 {
        let line =
            format!("tool call refusals suppressed={suppressed} session={session} root={root}");
        crate::slog_warn!("{line}");
    }
    let line = format!(
        "tool call refused: scoped route without preset tool={tool} session={session} root={root} channel={channel}"
    );
    crate::slog_warn!("{line}");
}

// A keyed shell may ask an untrusted consumer for permission, but the
// consumer's elicitation capability does not authorize shell observation.
pub(super) fn admission_trusted(
    identity: &super::RouteIdentity,
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
) -> bool {
    !matches!(identity.trust, super::BindTrust::Untrusted)
        || super::carrier_read_only::observes_tasks(identity, &call.name)
        || (call.call_key.is_some()
            && identity.consumer_elicitation_capable
            && matches!(call.name.as_str(), "bash" | "powershell"))
}

/// Shell capability refusals need no saved policy or database access.
pub(super) fn shell_capability_refusal(name: &str, trusted: bool) -> Option<ErrorBody> {
    (!trusted
        && matches!(
            name,
            "bash"
                | "powershell"
                | "bash_status"
                | "bash_kill"
                | "bash_write"
                | "bash_watch"
                | "bash_ack_completions"
        ))
    .then(|| {
        ErrorBody::new(
            errors::CAPABILITY_NOT_ADMITTED,
            "shell execution and observation require an admitted principal",
        )
    })
}

pub fn ledger_scope(
    scope: &subc_protocol::scope::ScopeStamp,
) -> crate::db::call_ledger::ScopeIdentity {
    crate::db::call_ledger::ScopeIdentity {
        owner: super::principal_id(&Some(scope.owner.clone())).unwrap(),
        scope_ref: scope.scope_ref.clone(),
        scope_epoch: scope.scope_epoch,
    }
}

pub(super) fn keyed_route_frame(
    decoded: &super::DecodedFrame,
    routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
) -> bool {
    let frame = &decoded.frame;
    routes
        .get(&super::route_key(frame.header.channel, frame.header.epoch))
        .is_some_and(|identity| identity.role == RouteRole::ToolProviderV1)
        && decoded
            .body()
            .is_ok_and(|body| body.get("call_key").and_then(Value::as_str).is_some())
}

pub(super) fn note_native_outcome(
    ctx: &crate::context::AppContext,
    key: Option<&crate::db::call_ledger::Key>,
    response: &crate::protocol::Response,
) {
    if let (Some(key), Some(db)) = (key, ctx.db()) {
        if let Ok(conn) = db.lock() {
            if let Err(error) = crate::db::call_ledger::note_native_outcome(&conn, key, response) {
                log::warn!("call ledger outcome recording failed: {error}");
            }
        }
    }
}

/// The edge parks admission replies outside the frame loop. The executor
/// commits admission before returning a frame to dispatch; terminal frames
/// pass through the same edge and are committed before reaching the socket.
/// Admission is asynchronous, so a yield that arrives right after its call
/// waits up to this long for the call to become live before it is answered.
const YIELD_ADMISSION_WAIT: Duration = Duration::from_secs(1);

pub struct LedgerEdge {
    calls: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), LedgerCall>>,
    received: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), ReceivedCall>>,
    waiting: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), LedgerWait>>,
    authorizing: std::sync::Mutex<std::collections::HashSet<super::ReverseCorrKey>>,
    ready: tokio::sync::mpsc::UnboundedSender<super::DecodedFrame>,
    recent_sweeps: std::sync::Mutex<
        std::collections::HashMap<crate::path_identity::ProjectRootId, std::time::Instant>,
    >,
    // How long a yield waits for its call's admission before it is answered.
    yield_admission_wait: Duration,
    attachers: attach::Attachers,
    #[cfg(test)]
    handoff_gate: Option<std::sync::Arc<AdmissionHandoffGate>>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct AdmissionHandoffGate {
    pub(super) entered: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) recorded_result: bool,
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static TEST_ADMISSION_HANDOFF: std::sync::Arc<AdmissionHandoffGate>;
}

#[cfg(test)]
thread_local! {
    // For cloned request JSON and permission arguments, count encoded bytes,
    // not estimated heap allocations. Response-body copies count vector lengths.
    // Include the request clone used to construct the owned ToolCallRequest.
    static KEYED_COPY_BYTES: std::cell::Cell<[usize; 3]> = const { std::cell::Cell::new([0; 3]) };
}

fn copy_call_json(value: &Value, kind: usize) -> Value {
    #[cfg(test)]
    KEYED_COPY_BYTES.with(|work| {
        let mut bytes = work.get();
        bytes[kind] += serde_json::to_vec(value).unwrap().len();
        work.set(bytes);
    });
    #[cfg(not(test))]
    let _ = kind;
    value.clone()
}

#[cfg(test)]
thread_local! {
    // Counts the ledger proxy's JSON parses of outgoing frame bodies.
    static PROXY_BODY_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// An outgoing body as the ledger proxy reads it, parsed on first use and at
/// most once per frame (`Null` when it is not JSON).
fn proxy_body<'a>(parsed: &'a mut Option<Value>, body: &[u8]) -> &'a Value {
    parsed.get_or_insert_with(|| {
        #[cfg(test)]
        PROXY_BODY_PARSES.with(|parses| parses.set(parses.get() + 1));
        serde_json::from_slice(body).unwrap_or(Value::Null)
    })
}

/// The hold in `outgoing` when it is a held reply. The code that builds a
/// held reply marks it; an unmarked body is still checked, but parsed only
/// when the `"held"` key appears in its bytes.
fn held_mark(
    outgoing: &super::WriterFrame,
    parsed: &mut Option<Value>,
) -> Option<super::wire::HeldMark> {
    if outgoing.header.ty != subc_protocol::FrameType::Response {
        return None;
    }
    if let Some(mark) = &outgoing.held_mark {
        return Some(mark.clone());
    }
    if !outgoing.body.windows(6).any(|bytes| bytes == b"\"held\"") {
        return None;
    }
    let body = proxy_body(parsed, &outgoing.body);
    if body.get("held").is_none() || body.get("isError").is_some() {
        return None;
    }
    let mark = super::wire::HeldMark {
        reason: body["held"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        yielded: body["held"]["yielded"] == true,
    };
    log::warn!(
        "held reply channel={} epoch={} corr={} reason={:?} reached the ledger proxy without the mark its producer sets",
        outgoing.header.channel,
        outgoing.header.epoch,
        outgoing.header.corr,
        mark.reason
    );
    Some(mark)
}

fn copy_terminal_body(body: &[u8]) -> Vec<u8> {
    #[cfg(test)]
    KEYED_COPY_BYTES.with(|work| {
        let mut bytes = work.get();
        bytes[2] += body.len();
        work.set(bytes);
    });
    body.to_vec()
}
struct ReceivedCall {
    key: crate::db::call_ledger::Key,
    live: tokio::sync::watch::Sender<bool>,
}

struct LedgerWait {
    admission: super::AdmissionWait,
    cancel: super::PersistentCancelSignal,
    terminal_claim: std::sync::Arc<std::sync::atomic::AtomicBool>,
    undispatched: Option<admission_close::Undispatched>,
    /// True once the wait attached to a call that already started
    /// (`Admission::Repeat` on a running row). Route close must not tell it
    /// the tool did not run.
    attached_repeat: bool,
    stop_report: Option<tokio::sync::oneshot::Sender<LedgerStopOutcome>>,
}

pub(super) enum LedgerStopOutcome {
    Stopped,
    Settled,
}

pub(super) struct LedgerStop {
    pub request: (super::RouteChannel, u64),
    pub confirmation: Option<tokio::sync::oneshot::Receiver<LedgerStopOutcome>>,
}

struct LedgerCall {
    root: crate::path_identity::ProjectRootId,
    key: crate::db::call_ledger::Key,
    shell: bool,
    detached: bool,
    detach_ready: Option<tokio::sync::oneshot::Receiver<()>>,
    expires_at: std::time::Instant,
    /// A `tool.withdraw` settled this held call before the frame loop filed
    /// its question; the request is answered `not_started` when it arrives.
    withdrawn: Option<&'static str>,
    /// Set for a `bash` or `bash_watch` call, which `tool.yield` may hand back.
    yieldable: Option<super::call_yield::YieldableTool>,
    /// A `tool.yield` was accepted for this call; a repeat answers
    /// `unknown_call`, as the contract asks.
    yielded: bool,
}

/// Test-only gate between a keyed call's durable admission and the frame
/// loop seeing its request (which, for a held shell call, files the
/// permission question). Lets a real-process test withdraw the call in that
/// window. With `AFT_TEST_LEDGER_ADMISSION_GATE` naming a path and a file at
/// that path, the admission writes `<path>.held` and waits, at most 60 s,
/// until the file is removed. Compiled only with `test-timing-hooks`.
#[cfg(feature = "test-timing-hooks")]
async fn admission_gate() {
    let Some(gate) = std::env::var_os("AFT_TEST_LEDGER_ADMISSION_GATE") else {
        return;
    };
    let gate = std::path::PathBuf::from(gate);
    if !gate.exists() {
        return;
    }
    let mut held = gate.clone().into_os_string();
    held.push(".held");
    if std::fs::write(&held, b"held").is_err() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while gate.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
#[cfg(not(feature = "test-timing-hooks"))]
async fn admission_gate() {}

/// The role operations that read or change the call ledger.
fn custody_operation(name: &str) -> bool {
    matches!(name, "tool.withdraw" | "late_results" | "late_results.ack")
}

/// The largest body a role reply may carry: one subc frame. Withdraw answers
/// and late-results pages are bounded by it, never by the tool-response limit.
pub(super) const ROLE_REPLY_BODY_LIMIT: usize = super::wire::CLIENT_REPLY_BODY_LIMIT;

/// A custody request whose caller checks passed and that now needs the ledger.
enum Custody {
    Withdraw {
        key: crate::db::call_ledger::Key,
        /// The scope's owner named no carrier and is treated as the carrier;
        /// finding no record of its own is then a refusal, not `unknown_call`.
        owner_as_carrier: bool,
        waiter_digest: Option<String>,
    },
    Late(LateCustody),
}

enum LateCustody {
    Read(cortexkit_role_tool_provider::late_results::LateResultsRequest),
    Ack(cortexkit_role_tool_provider::late_results::AckRequest),
}

/// The canonical principal spelling of the route's verified caller: the same
/// rendering the ledger keys carriers by and scope stamps name owners by.
fn route_principal(identity: &super::RouteIdentity) -> String {
    LedgerEdge::key(identity, "").carrier
}

fn role_scope(
    scope: &crate::db::call_ledger::ScopeIdentity,
) -> cortexkit_role_tool_provider::scope::ScopeIdentity {
    cortexkit_role_tool_provider::scope::ScopeIdentity {
        owner: scope.owner.clone(),
        scope_ref: scope.scope_ref.clone(),
        scope_epoch: scope.scope_epoch,
    }
}

/// The caller checks and argument decoding of a custody request, which need
/// no ledger access. A failure is the route error to answer with.
fn custody_request(
    op: &str,
    body: &Value,
    identity: &super::RouteIdentity,
) -> Result<Custody, ErrorBody> {
    use cortexkit_role_tool_provider::withdraw::{
        parse_withdraw_request, resolve_carrier, CarrierResolution,
    };
    let arguments = || body.get("arguments").cloned().unwrap_or_else(|| json!({}));
    match op {
        "tool.withdraw" => {
            let request: cortexkit_role_tool_provider::call::ToolCallRequest =
                serde_json::from_value(body.clone())
                    .map_err(|error| errors::invalid_request("arguments", error.to_string()))?;
            let arguments = parse_withdraw_request(&request)?;
            let caller = route_principal(identity);
            let stamp = identity
                .scope
                .as_ref()
                .map(|scope| role_scope(&ledger_scope(scope)));
            let (carrier, owner_as_carrier) =
                match resolve_carrier(&caller, stamp.as_ref(), &arguments)
                    .map_err(|problem| problem.error())?
                {
                    CarrierResolution::Carrier(carrier) => (carrier, false),
                    CarrierResolution::OwnerAsCarrier(owner) => (owner, true),
                };
            Ok(Custody::Withdraw {
                key: crate::db::call_ledger::Key {
                    carrier,
                    call_key: arguments.call_key,
                },
                owner_as_carrier,
                waiter_digest: None,
            })
        }
        _ => late_custody_request(op, arguments()).map(Custody::Late),
    }
}

fn late_custody_request(op: &str, arguments: Value) -> Result<LateCustody, ErrorBody> {
    use cortexkit_role_tool_provider::late_results::{AckRequest, LateResultsRequest};
    match op {
        "late_results" => {
            serde_json::from_value::<LateResultsRequest>(arguments).map(LateCustody::Read)
        }
        _ => serde_json::from_value::<AckRequest>(arguments).map(LateCustody::Ack),
    }
    .map_err(|error| errors::invalid_request("arguments", error.to_string()))
}

fn run_late_custody(
    conn: &rusqlite::Connection,
    request: LateCustody,
    custodian: &str,
    held_updates: bool,
) -> Result<Vec<u8>, ErrorBody> {
    use crate::db::call_ledger as ledger;
    let unavailable = |error: rusqlite::Error| {
        ErrorBody::new("database_unavailable", error.to_string())
            .with_detail(json!({"retryable":false}))
    };
    match request {
        LateCustody::Read(request) => ledger::late_results_for_consumer(
            conn,
            custodian,
            ledger::provider_incarnation(),
            request.since.as_ref(),
            request.limit,
            ledger::now_ms(),
            ROLE_REPLY_BODY_LIMIT,
            held_updates,
        )
        .map_err(unavailable)?,
        LateCustody::Ack(request) => ledger::ack_through(
            conn,
            custodian,
            ledger::provider_incarnation(),
            &request.through,
        )
        .map_err(unavailable)?
        .map(|_| b"{}".to_vec()),
    }
}

/// A project-free feed uses the same ledger and rules about which callers
/// receive structured result data as a project route. Database work stays off
/// the frame loop.
#[allow(clippy::too_many_arguments)]
pub(super) fn project_free_custody(
    writer: &super::WriterSender,
    frame: &subc_protocol::Frame,
    metrics: &std::sync::Arc<super::DispatchPathMetrics>,
    app: std::sync::Arc<crate::context::App>,
    database: std::path::PathBuf,
    op: &str,
    arguments: Value,
    custodian: String,
    model_only: bool,
    held_updates: bool,
) {
    let request = frame.clone();
    let writer = writer.clone();
    let metrics = metrics.clone();
    let decoded = late_custody_request(op, arguments);
    let op = op.to_owned();
    tokio::spawn(async move {
        let result = match decoded {
            Err(error) => Err(error),
            Ok(decoded) => tokio::task::spawn_blocking(move || {
                let unavailable = |message: String| {
                    ErrorBody::new("database_unavailable", message)
                        .with_detail(json!({"retryable":false}))
                };
                let db = app
                    .open_db(&database)
                    .map_err(|error| unavailable(error.to_string()))?;
                let conn = db
                    .lock()
                    .map_err(|_| unavailable("call ledger database mutex is poisoned".into()))?;
                run_late_custody(&conn, decoded, &custodian, held_updates)
            })
            .await
            .unwrap_or_else(|_| {
                Err(ErrorBody::new(
                    "executor_failure",
                    format!("{op} did not complete"),
                ))
            }),
        };
        let result = result.and_then(|body| {
            let mut policy = super::wire::ToolResponsePolicy::for_retention();
            policy.model_only = model_only;
            policy.project_custody_body(body).map_err(|_| {
                ErrorBody::new("internal_error", "retained tool reply could not be decoded")
            })
        });
        match result {
            Err(error) => {
                let _ = super::send_provider_error(&writer, &metrics, &request, error).await;
            }
            Ok(body) => {
                if let Ok(frame) = subc_protocol::Frame::build_with_version(
                    request.header.ver,
                    subc_protocol::FrameType::Response,
                    request.header.flags,
                    request.header.channel,
                    request.header.epoch,
                    request.header.corr,
                    body,
                ) {
                    let _ = super::send_reliable_writer_frame(
                        &writer,
                        &metrics,
                        frame,
                        "custody reply",
                    )
                    .await;
                }
            }
        }
    });
}

/// What a custody executor job produced: the reply body, and whether a held
/// call was withdrawn so its request must be ended.
struct CustodyReply {
    body: Vec<u8>,
    withdrawn_key: Option<crate::db::call_ledger::Key>,
    /// A withdrawn running call whose task this root's registry does not
    /// hold. `body` is its answer, not stored yet: the kill must run on the
    /// root that owns the task before the answer is stored and sent.
    kill_elsewhere: Option<WithdrawKill>,
}

/// The kill a withdraw still owes, and the answer to store once it lands.
struct WithdrawKill {
    key: crate::db::call_ledger::Key,
    task: String,
    body: Vec<u8>,
}

/// The refusal for a withdraw whose running call is not yet confirmed
/// stopped: its task is still alive, or whether it is cannot be checked yet.
/// The withdrawal was accepted but no answer was stored, so it stays owed: the
/// caller retries (`withdraw_pending` is retryable and carries no delay hint,
/// so the caller's own backoff applies) and the retry tries the kill again.
/// The task and the reason are logged by the caller, not sent.
fn withdraw_not_confirmed() -> ErrorBody {
    errors::withdraw_pending(None)
}

/// Store a withdraw's answer once its kill landed (or was not needed), and
/// return the answer every later withdraw will get.
fn freeze_withdraw_answer(
    ctx: &crate::context::AppContext,
    kill: &WithdrawKill,
) -> Result<Vec<u8>, ErrorBody> {
    let unavailable = |message: String| {
        ErrorBody::new("database_unavailable", message).with_detail(json!({"retryable": false}))
    };
    let db = ctx
        .db()
        .ok_or_else(|| unavailable("call ledger is unavailable".into()))?;
    let conn = db
        .lock()
        .map_err(|_| unavailable("call ledger database mutex is poisoned".into()))?;
    crate::db::call_ledger::freeze_withdraw_answer(&conn, &kill.key, &kill.body)
        .map_err(|error| unavailable(error.to_string()))
}

/// Stop a withdrawn running call's task through `ctx`'s task registry (each
/// project root has its own), then store the withdraw's answer. When that
/// registry does not hold the task, its persisted process identity must prove
/// it stopped, or its record must already be terminal. An uncheckable identity
/// leaves the answer unfrozen so withdrawal can be retried.
fn kill_withdrawn_call(
    ctx: &crate::context::AppContext,
    kill: &WithdrawKill,
) -> Result<Vec<u8>, ErrorBody> {
    if ctx.bash_background().holds_task(&kill.task) {
        // The ledger lock must not be held here: killing persists the task's
        // terminal state through the same `aft.db` connection.
        if let Err(error) = ctx.bash_background().kill_withdrawn(&kill.task) {
            log::warn!("withdrawn call task {} was not killed: {error}", kill.task);
            return Err(withdraw_not_confirmed());
        }
        return freeze_withdraw_answer(ctx, kill);
    }
    let record = ctx.db().and_then(|db| {
        let conn = db.lock().ok()?;
        crate::db::bash_tasks::bash_task_by_id(&conn, &kill.task)
            .ok()
            .flatten()
    });
    let stopped = record.is_some_and(|row| {
        matches!(
            row.status.as_str(),
            "completed" | "failed" | "killed" | "timed_out"
        ) || ctx.bash_background().unregistered_task_process_liveness(
            &crate::bash_background::persistence::PersistedTask::from(row),
        ) == crate::process_identity::ProcessLiveness::Gone
    });
    if stopped {
        return freeze_withdraw_answer(ctx, kill);
    }
    log::warn!(
        "withdrawn call task {} was not killed: no bound project root holds it",
        kill.task
    );
    Err(withdraw_not_confirmed())
}

/// Runs a custody request against the route root's ledger, on the actor's
/// own `aft.db` connection.
fn run_custody(
    ctx: &crate::context::AppContext,
    request: Custody,
    custodian: &str,
    stamp: Option<&crate::db::call_ledger::ScopeIdentity>,
    request_id: &str,
    held_updates: bool,
    new_step_record: &mut bool,
) -> Result<CustodyReply, ErrorBody> {
    use crate::db::call_ledger::{self as ledger, Withdrawal};
    use cortexkit_role_tool_provider::withdraw::{CallerProblem, WithdrawAnswer};
    if let Some(refusal) = ctx.database_runtime_refusal(request_id, "bash") {
        return Err(ErrorBody::new(
            refusal.data["code"]
                .as_str()
                .unwrap_or("database_unavailable"),
            refusal.data["message"]
                .as_str()
                .unwrap_or("call ledger is unavailable"),
        )
        .with_detail(json!({"retryable": refusal.data["retryable"]})));
    }
    let unavailable = |message: String| {
        ErrorBody::new("database_unavailable", message).with_detail(json!({"retryable": false}))
    };
    let db = ctx
        .db()
        .ok_or_else(|| unavailable("call ledger is unavailable".into()))?;
    let now = crate::db::call_ledger::now_ms();
    match request {
        Custody::Withdraw {
            key,
            owner_as_carrier,
            waiter_digest,
        } => {
            let found = {
                let conn = db
                    .lock()
                    .map_err(|_| unavailable("call ledger database mutex is poisoned".into()))?;
                let (withdrawal, inserted) = ledger::withdraw_with_waiter(
                    &conn,
                    &key,
                    stamp,
                    now,
                    ROLE_REPLY_BODY_LIMIT,
                    waiter_digest.as_deref(),
                )
                .map_err(|error| unavailable(error.to_string()))?;
                *new_step_record = inserted;
                withdrawal
            };
            match found {
                Withdrawal::UnknownCall if owner_as_carrier => {
                    Err(CallerProblem::CarrierRequired.error())
                }
                Withdrawal::UnknownCall => Ok(CustodyReply {
                    body: serde_json::to_vec(&WithdrawAnswer::UnknownCall.encode())
                        .expect("withdraw answers are JSON"),
                    withdrawn_key: None,
                    kill_elsewhere: None,
                }),
                Withdrawal::NotPermitted => Err(CallerProblem::NotPermitted.error()),
                Withdrawal::Answer {
                    body,
                    kill_task,
                    held_withdrawn,
                } => {
                    let withdrawn_key = held_withdrawn.then_some(key.clone());
                    let Some(task) = kill_task else {
                        return Ok(CustodyReply {
                            body,
                            withdrawn_key,
                            kill_elsewhere: None,
                        });
                    };
                    let kill = WithdrawKill { key, task, body };
                    // A codemode program's shell calls run on its head's root,
                    // which may differ from the root its own route is bound
                    // to; their tasks are then in the head root's registry.
                    if !ctx.bash_background().holds_task(&kill.task) {
                        return Ok(CustodyReply {
                            body: Vec::new(),
                            withdrawn_key,
                            kill_elsewhere: Some(kill),
                        });
                    }
                    Ok(CustodyReply {
                        body: kill_withdrawn_call(ctx, &kill)?,
                        withdrawn_key,
                        kill_elsewhere: None,
                    })
                }
            }
        }
        Custody::Late(request) => {
            let conn = db
                .lock()
                .map_err(|_| unavailable("call ledger database mutex is poisoned".into()))?;
            run_late_custody(&conn, request, custodian, held_updates).map(|body| CustodyReply {
                body,
                withdrawn_key: None,
                kill_elsewhere: None,
            })
        }
    }
}

/// Runs a withdraw's owed kill on the project root whose registry holds the
/// task, then stores and returns the answer. When no bound root holds it, the
/// custody root checks the task's record instead (see [`kill_withdrawn_call`]).
async fn kill_on_owning_root(
    executor: &std::sync::Arc<crate::context::Executor>,
    custody_root: crate::path_identity::ProjectRootId,
    kill: WithdrawKill,
    op: &str,
) -> Result<Vec<u8>, ErrorBody> {
    use super::*;
    let root = executor
        .actor_entries()
        .into_iter()
        .find(|(_, ctx)| ctx.bash_background().holds_task(&kill.task))
        .map_or(custody_root, |(root, _)| root);
    let request_id = format!("{op}-kill-{}", kill.task);
    let (result_tx, result_rx) = oneshot::channel();
    let rx = executor.submit_async(
        root,
        Lane::Mutating,
        request_id.clone(),
        Box::new(move |ctx| {
            let _ = result_tx.send(kill_withdrawn_call(ctx, &kill));
            Response::success(request_id, json!({}))
        }),
    );
    let response = await_executor_response(rx, op.to_owned()).await;
    result_rx.await.unwrap_or_else(|_| {
        Err(
            ErrorBody::new("executor_failure", format!("{op} kill did not complete"))
                .with_detail(response.data),
        )
    })
}

impl LedgerEdge {
    #[cfg(test)]
    pub(super) fn retain_shell_for_egress_test(
        &self,
        root: crate::path_identity::ProjectRootId,
        route: super::RouteChannel,
        corr: u64,
    ) {
        self.calls.lock().unwrap().insert(
            (route, corr),
            LedgerCall {
                root,
                key: crate::db::call_ledger::Key {
                    carrier: "egress-test".into(),
                    call_key: "held-detach".into(),
                },
                shell: true,
                detached: false,
                detach_ready: None,
                expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
                withdrawn: None,
                yieldable: None,
                yielded: false,
            },
        );
    }
    pub fn new() -> (
        std::sync::Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<super::DecodedFrame>,
    ) {
        Self::with_yield_admission_wait(YIELD_ADMISSION_WAIT)
    }

    fn with_yield_admission_wait(
        yield_admission_wait: Duration,
    ) -> (
        std::sync::Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<super::DecodedFrame>,
    ) {
        let _ = crate::db::call_ledger::provider_incarnation();
        let (ready, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            std::sync::Arc::new(Self {
                calls: Default::default(),
                received: Default::default(),
                waiting: Default::default(),
                recent_sweeps: Default::default(),
                authorizing: Default::default(),
                ready,
                yield_admission_wait,
                attachers: Default::default(),
                #[cfg(test)]
                handoff_gate: TEST_ADMISSION_HANDOFF.try_with(Clone::clone).ok(),
            }),
            receiver,
        )
    }

    /// A test that holds admission on purpose can't depend on finishing its
    /// checks inside the production wait on a loaded machine.
    #[cfg(test)]
    pub(super) fn new_with_yield_admission_wait(
        yield_admission_wait: Duration,
    ) -> (
        std::sync::Arc<Self>,
        tokio::sync::mpsc::UnboundedReceiver<super::DecodedFrame>,
    ) {
        Self::with_yield_admission_wait(yield_admission_wait)
    }

    // Checking a stepped call's key and later admitting it share this per-root 250 ms throttle.
    fn sweep_due(
        &self,
        root: &crate::path_identity::ProjectRootId,
        now: std::time::Instant,
    ) -> bool {
        let mut recent = self.recent_sweeps.lock().unwrap();
        recent.retain(|_, last| now.saturating_duration_since(*last) < super::DRAIN_TICK_PERIOD);
        if recent.contains_key(root) {
            return false;
        }
        recent.insert(root.clone(), now);
        true
    }

    pub fn key(identity: &super::RouteIdentity, call_key: &str) -> crate::db::call_ledger::Key {
        // A codemode call runs with its head agent's principal, but its
        // ledger rows belong to the run route that sent it.
        let principal = identity
            .run_owner
            .as_ref()
            .map_or(&identity.spawn_principal, |owner| &owner.run_principal);
        let carrier = if super::occipital_route(identity) {
            identity
                .scope
                .as_ref()
                .map(|scope| {
                    format!(
                        "reserved:occipital#{}",
                        serde_json::to_string(&json!([
                            super::principal_id(&Some(scope.owner.clone())).unwrap(),
                            scope.scope_ref,
                            scope.scope_epoch.to_string()
                        ]))
                        .expect("scope tuple serializes")
                    )
                })
                .unwrap_or_else(|| ledger_carrier(principal))
        } else {
            ledger_carrier(principal)
        };
        crate::db::call_ledger::Key {
            carrier,
            call_key: call_key.into(),
        }
    }

    /// Track received keys before waiting for stored access rules or database work.
    /// The observers neither send replies nor count as held requests.
    pub(super) fn note_received(
        &self,
        decoded: &super::DecodedFrame,
        routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
    ) {
        let route = super::route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let Some(identity) = routes
            .get(&route)
            .filter(|identity| identity.role == RouteRole::ToolProviderV1)
        else {
            return;
        };
        let Ok(body) = decoded.body() else {
            return;
        };
        if body
            .get("op")
            .is_some_and(|op| op.as_str() != Some("tool.call"))
            || body
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(recognized_operation)
        {
            return;
        }
        let Some(call_key) = body.get("call_key").and_then(Value::as_str) else {
            return;
        };
        if cortexkit_role_tool_provider::call::validate_call_key(call_key).is_err() {
            return;
        }
        self.received
            .lock()
            .unwrap()
            .entry((route, decoded.frame.header.corr))
            .or_insert_with(|| ReceivedCall {
                key: Self::key(identity, call_key),
                live: tokio::sync::watch::channel(false).0,
            });
    }

    fn has_live_key(
        &self,
        key: &crate::db::call_ledger::Key,
        except: Option<(super::RouteChannel, u64)>,
        step: &super::step_order::StepOrder,
    ) -> bool {
        if self
            .received
            .lock()
            .unwrap()
            .iter()
            .any(|(&request, call)| {
                Some(request) != except && &call.key == key && !step.owns(request)
            })
        {
            return true;
        }
        self.calls
            .lock()
            .unwrap()
            .values()
            .any(|call| &call.key == key)
    }

    /// Returns the frame unchanged for keyless, legacy and refused calls.
    /// A refused admission never consumes a key or writes a row.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn defer(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
    ) -> Result<(), super::DecodedFrame> {
        self.defer_after_step(decoded, routes, executor, writer, metrics, None)
    }

    pub(super) fn defer_after_step(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
        resume: Option<super::step_order::Resume>,
    ) -> Result<(), super::DecodedFrame> {
        use super::*;
        use crate::db::call_ledger::{self as ledger, Admission, State};
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let Some(identity) = routes
            .get(&route)
            .filter(|i| i.role == RouteRole::ToolProviderV1)
            .cloned()
        else {
            return Err(decoded);
        };
        let Ok(body) = decoded.body() else {
            return Err(decoded);
        };
        if body.get("op").is_none() {
            if let Some(op) = body
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| custody_operation(name))
            {
                let op = op.to_owned();
                let body = body.clone();
                self.custody(decoded, &op, &body, identity, executor, writer, metrics);
                return Ok(());
            }
            if body.get("name").and_then(Value::as_str) == Some(super::call_yield::TOOL_YIELD) {
                let body = body.clone();
                self.call_yield(decoded, &body, &identity, executor, writer, metrics);
                return Ok(());
            }
        }
        if body
            .get("op")
            .and_then(Value::as_str)
            .is_some_and(|op| op != "tool.call")
            || body
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(recognized_operation)
        {
            return Err(decoded);
        }
        let Ok(mut call) = serde_json::from_value::<
            cortexkit_role_tool_provider::call::ToolCallRequest,
        >(copy_call_json(body, 0)) else {
            return Err(decoded);
        };
        route_head_call_name(&mut call, identity.scope.is_some());
        let Some(call_key) = call.call_key.as_deref() else {
            return Err(decoded);
        };
        let carrier = super::occipital_carrier_route(&identity);
        let admitted = if carrier {
            super::carrier_read_only::admit(&identity, body).and_then(|()| {
                super::carrier_read_only::admit_operation(&identity, &call.name, &call.arguments)
                    .map(|_| ())
            })
        } else if super::occipital_route(&identity) {
            return Err(decoded);
        } else {
            admit_for_session(
                &call,
                identity.scope.is_some(),
                &identity.disabled_tools,
                crate::bash_background::powershell_available(),
                &identity.session,
                admission_trusted(&identity, &call),
                head_catalog_key(&identity).is_some(),
            )
            .and_then(|_| super::rich_ui::admission::reject_non_carrier(&call.arguments))
        };
        if admitted.is_err() {
            return Err(decoded);
        };
        let held = matches!(identity.trust, BindTrust::Untrusted)
            && matches!(call.name.as_str(), "bash" | "powershell");
        if held {
            let mut plan_args = copy_call_json(&call.arguments, 1);
            if !identity.consumer_elicitation_capable
                || plan_args.get("sandbox").and_then(Value::as_str) == Some("host")
            {
                return Err(decoded);
            };
            if call.name == "powershell" {
                plan_args
                    .as_object_mut()
                    .unwrap()
                    .insert("shell".into(), json!("powershell"));
            }
            if bash::prepare_bash_elicitation_plan(&plan_args, &identity.project_root).is_err() {
                return Err(decoded);
            };
        }
        let key = Self::key(&identity, call_key);
        if let Some(response) = executor
            .actor_context(&identity.root)
            .and_then(|ctx| ctx.database_runtime_refusal("ledger-admission", "bash"))
        {
            let writer = writer.clone();
            let metrics = metrics.clone();
            tokio::spawn(async move {
                let result = ledger_refusal_result(&call, response, &identity.project_root);
                let outgoing = if carrier {
                    super::wire::build_carrier_response_frame(
                        &decoded.frame,
                        None,
                        super::rich_ui::carrier::error_body(
                            result.response.data["code"].as_str().unwrap_or("unknown"),
                        ),
                    )
                } else {
                    build_tool_response_frame(
                        decoded.frame.header.ver,
                        route,
                        decoded.frame.header.corr,
                        decoded.frame.header.flags,
                        &result,
                        identity.reply_policy(),
                    )
                };
                if let Ok(frame) = outgoing {
                    let _ = send_reliable_writer_frame(&writer, &metrics, frame, "ledger refusal")
                        .await;
                }
            });
            return Ok(());
        }
        // Carrier observations must not enter the scope owner's ack sequence,
        // late-results feed or retention accounting.
        let scope = if super::occipital_route(&identity) {
            None
        } else {
            identity.scope.as_ref().map(ledger_scope)
        };
        // composition_digest is the role crate's SHA-256 over JCS, without
        // schema-description projection. Hash before server shell injections.
        let digest = composition_digest(
            &json!({"name":call.name,"schema_pin":call.schema_pin,"arguments":call.arguments}),
        )
        .expect("admitted JSON has canonical bytes");
        let include_tool_result_body = identity.tool_result_body && !carrier;
        let candidate = step_order::LedgerCall {
            key: key.clone(),
            digest,
            scope,
        };
        let gate_checked = matches!(&resume, Some(step_order::Resume::Allowed));
        let replay = match resume {
            Some(step_order::Resume::Replay(result)) => Some(*result),
            _ => None,
        };
        let decoded = if !gate_checked && replay.is_none() && body.get("step").is_some() {
            let id = format!("step-key-{}-{}", route.channel, decoded.frame.header.corr);
            self.note_received(&decoded, routes);
            match metrics
                .step_order
                .begin_key_check(decoded, &identity, candidate.clone())
            {
                Ok(check) => {
                    let sweep_due = self.sweep_due(&identity.root, Instant::now());
                    let (result_tx, result_rx) = oneshot::channel();
                    let rx = executor.submit_async(
                        identity.root.clone(),
                        Lane::CallLedger,
                        id.clone(),
                        Box::new(move |ctx| {
                            let result = ledger_admission::run(
                                ctx,
                                &id,
                                candidate,
                                None,
                                include_tool_result_body,
                                sweep_due,
                            )
                            .map(|result| result.map(|(admission, _)| admission));
                            let _ = result_tx.send(result);
                            Response::success(id, json!({}))
                        }),
                    );
                    let metrics = metrics.clone();
                    tokio::spawn(async move {
                        let response = await_executor_response(rx, "ledger-admission".into()).await;
                        metrics
                            .step_order
                            .key_checked(&check, result_rx.await.unwrap_or(Err(response)));
                    });
                    return Ok(());
                }
                Err(decoded) => decoded,
            }
        } else {
            decoded
        };
        let edge = self.clone();
        let repeat_executor = executor.clone();
        let writer = writer.clone();
        let metrics = metrics.clone();
        let root = identity.root.clone();
        let request_id = format!("ledger-{}-{}", route.channel, decoded.frame.header.corr);
        let response_key = key.clone();
        let cancel = PersistentCancelSignal::new();
        let terminal_claim = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admission = AdmissionWait::from_decoded(&decoded, &call.name);
        self.note_received(&decoded, routes);
        self.waiting.lock().unwrap().insert(
            (route, decoded.frame.header.corr),
            LedgerWait {
                admission,
                cancel: cancel.clone(),
                terminal_claim: terminal_claim.clone(),
                undispatched: None,
                attached_repeat: false,
                stop_report: None,
            },
        );
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let rx = if let Some(replay) = replay {
            // A probe that found a row already selected the replay under the
            // durable admission transaction. Do not retry it as a new call.
            let _ = result_tx.send(replay.map(|admission| (admission, None)));
            None
        } else {
            let sweep_due = self.sweep_due(&root, Instant::now());
            // The ledger lane cannot wait behind the tool's dependency wait.
            Some(executor.submit_async(
                root.clone(),
                Lane::CallLedger,
                request_id.clone(),
                Box::new(move |ctx| {
                    let state = if held {
                        State::Prepared
                    } else {
                        State::DispatchStarted
                    };
                    let result = ledger_admission::run(
                        ctx,
                        &request_id,
                        candidate,
                        Some(state),
                        include_tool_result_body,
                        sweep_due,
                    )
                    .map(|result| result.expect("fresh admission permits creating a row"));
                    let _ = result_tx.send(result);
                    Response::success(request_id, json!({}))
                }),
            ))
        };
        tokio::spawn(async move {
            let response = match rx {
                Some(rx) => Some(await_executor_response(rx, "ledger-admission".into()).await),
                None => None,
            };
            let result = result_rx
                .await
                .unwrap_or_else(|_| Err(response.expect("probe already sent its result")));
            match result {
                Ok((Admission::New, mut undispatched)) => {
                    let admitted = {
                        let mut waiting = edge.waiting.lock().unwrap();
                        let wait = waiting.get_mut(&(route, decoded.frame.header.corr));
                        if let Some(wait) = wait {
                            super::rich_ui::display::register(&response_key, &identity, &call);
                            wait.undispatched = undispatched.take();
                            if let Some(report) = wait.stop_report.take() {
                                let _ = report.send(LedgerStopOutcome::Stopped);
                            }
                            edge.calls.lock().unwrap().insert(
                                (route, decoded.frame.header.corr),
                                LedgerCall {
                                    root: root.clone(),
                                    key: response_key.clone(),
                                    expires_at: std::time::Instant::now()
                                        + bash_elicitation_timeout(),
                                    withdrawn: None,
                                    shell: matches!(call.name.as_str(), "bash" | "powershell"),
                                    yieldable: super::call_yield::YieldableTool::of(&call.name),
                                    yielded: false,
                                    detached: false,
                                    detach_ready: None,
                                },
                            );
                            if let Some(received) = edge
                                .received
                                .lock()
                                .unwrap()
                                .get(&(route, decoded.frame.header.corr))
                            {
                                let _ = received.live.send_replace(true);
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if !admitted {
                        if let Some(new) = undispatched {
                            new.settle();
                        }
                        return;
                    }
                    // Without `test-timing-hooks` the gate is an empty async fn:
                    // it completes on its first poll and never yields, so the
                    // admission check above and the send stay one step on the
                    // frame loop's single-threaded runtime.
                    admission_gate().await;
                    #[cfg(test)]
                    if let Some(gate) = edge
                        .handoff_gate
                        .as_ref()
                        .filter(|gate| !gate.recorded_result)
                    {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    let _ = edge.ready.send(decoded);
                }
                Ok((Admission::Repeat(row), _)) if row.state != State::Settled => {
                    // Repeats observe the same durable execution, including a
                    // bash command that AFT recovered after a restart. An ack
                    // can retire that execution and free its key, even for
                    // identical arguments.
                    let event_id = row.event_id;
                    let Some(_attached) = edge.attachers.join(&root, &response_key) else {
                        if !terminal_claim.swap(true, Ordering::SeqCst) {
                            edge.finish_waiting(&decoded.frame);
                            let error = ErrorBody::new(
                                "database_unavailable",
                                "call ledger attachment is unavailable",
                            );
                            let error = error.with_detail(json!({"retryable":true}));
                            let _ =
                                send_provider_error(&writer, &metrics, &decoded.frame, error).await;
                        }
                        return;
                    };
                    // From here the wait observes a call that already started.
                    // Route close must not claim the tool did not run.
                    if let Some(wait) = edge
                        .waiting
                        .lock()
                        .unwrap()
                        .get_mut(&(route, decoded.frame.header.corr))
                    {
                        wait.attached_repeat = true;
                    }
                    loop {
                        if terminal_claim.load(Ordering::SeqCst) {
                            break;
                        }
                        let cancelled_before_read = cancel.is_cancelled();
                        if cancelled_before_read && !edge.stop_owns_wait(&decoded.frame) {
                            if terminal_claim.swap(true, Ordering::SeqCst) {
                                break;
                            }
                            let frame = Self::cancelled_frame(&decoded.frame).unwrap();
                            edge.finish_waiting(&decoded.frame);
                            let _ = send_reliable_writer_frame(
                                &writer,
                                &metrics,
                                frame,
                                "cancelled ledger attachment",
                            )
                            .await;
                            break;
                        }
                        // Register before the read, so a settlement that
                        // commits after it still wakes this repeat.
                        let settled = ledger::SETTLED_WATCH.notified();
                        tokio::pin!(settled);
                        settled.as_mut().enable();
                        let key = response_key.clone();
                        let event_id = event_id.clone();
                        let (row_tx, row_rx) = oneshot::channel();
                        let rx = repeat_executor.submit_async(
                            root.clone(),
                            Lane::CallLedger,
                            "ledger-attach".into(),
                            Box::new(move |ctx| {
                                let read =
                                    attach::read(ctx, &key, &event_id, include_tool_result_body);
                                let _ = row_tx.send(read);
                                Response::success("ledger-attach", json!({}))
                            }),
                        );
                        tokio::select! {
                            _ = await_executor_response(rx, "ledger-attach".into()) => {},
                            _ = cancel.cancelled(), if !cancelled_before_read => continue,
                        }
                        let read = row_rx.await.unwrap_or(attach::AttachRead::Unavailable);
                        let (frame, source) = match read {
                            attach::AttachRead::Running => {
                                // Only an identity-matching running row read after the
                                // stop token proves the repeat attachment can be stopped.
                                // A missing or unreadable row keeps its own response.
                                if edge.stop_owns_wait(&decoded.frame) {
                                    if !cancelled_before_read {
                                        continue;
                                    }
                                    if terminal_claim.swap(true, Ordering::SeqCst) {
                                        break;
                                    }
                                    edge.report_wait_stop(
                                        &decoded.frame,
                                        LedgerStopOutcome::Stopped,
                                    );
                                    edge.finish_waiting(&decoded.frame);
                                    let _ = send_reliable_writer_frame(
                                        &writer,
                                        &metrics,
                                        Self::cancelled_frame(&decoded.frame).unwrap(),
                                        "session-stopped ledger attachment",
                                    )
                                    .await;
                                    break;
                                }
                                tokio::select! {
                                    _ = settled => {},
                                    _ = tokio::time::sleep(attach::ATTACH_RECHECK) => {},
                                    _ = cancel.cancelled() => {},
                                }
                                continue;
                            }
                            // Every other read ends this request; answer it
                            // only if no other path already has.
                            _ if terminal_claim.swap(true, Ordering::SeqCst) => break,
                            attach::AttachRead::Unavailable => {
                                edge.finish_waiting(&decoded.frame);
                                let _ = send_provider_error(
                                    &writer,
                                    &metrics,
                                    &decoded.frame,
                                    ErrorBody::new(
                                        "database_unavailable",
                                        "call ledger attachment is unavailable",
                                    )
                                    .with_detail(json!({"retryable":false})),
                                )
                                .await;
                                break;
                            }
                            // The result this repeat attached to was acknowledged
                            // and deleted; a row under the same key now is a
                            // later call's, never this one's.
                            attach::AttachRead::Gone => {
                                let recorded = ledger::not_retained(&response_key, "unknown");
                                let frame = if edge.stop_owns_wait(&decoded.frame) {
                                    edge.finish_waiting(&decoded.frame);
                                    Self::replay(&decoded.frame, &recorded)
                                        .map_err(super::SubcError::FrameBuild)
                                } else {
                                    edge.finish_replay(&decoded.frame, &recorded)
                                };
                                (frame, None)
                            }
                            attach::AttachRead::Settled(row) => (
                                edge.finish_recorded_result(
                                    &decoded.frame,
                                    &response_key,
                                    row.frame.as_ref(),
                                ),
                                row.tool_result_source,
                            ),
                        };
                        if let Ok(frame) = frame {
                            let _ = send_reliable_writer_frame(
                                &writer,
                                &metrics,
                                if carrier {
                                    WriterFrame::plain(frame)
                                } else {
                                    WriterFrame::retained_tool_response_with_source(
                                        frame,
                                        identity.reply_policy(),
                                        call.arguments.get("path").and_then(Value::as_str),
                                        source,
                                    )
                                },
                                "attached ledger result",
                            )
                            .await;
                        }
                        break;
                    }
                }
                Ok((Admission::Repeat(row), _)) => {
                    #[cfg(test)]
                    if let Some(gate) = edge
                        .handoff_gate
                        .as_ref()
                        .filter(|gate| gate.recorded_result)
                    {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    if terminal_claim.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    if let Ok(frame) = edge.finish_recorded_result(
                        &decoded.frame,
                        &response_key,
                        row.frame.as_ref(),
                    ) {
                        let _ = send_reliable_writer_frame(
                            &writer,
                            &metrics,
                            if carrier {
                                WriterFrame::plain(frame)
                            } else {
                                WriterFrame::retained_tool_response_with_source(
                                    frame,
                                    identity.reply_policy(),
                                    call.arguments.get("path").and_then(Value::as_str),
                                    row.tool_result_source,
                                )
                            },
                            "ledger replay",
                        )
                        .await;
                    }
                }
                Ok((Admission::Conflict, _)) => {
                    if terminal_claim.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    let error = errors::invalid_request(
                        "call_key",
                        "key already names different content or scope",
                    );
                    let recorded = ledger::RecordedFrame {
                        ty: FrameType::Error,
                        body: serde_json::to_vec(&error).unwrap(),
                    };
                    if let Ok(frame) = edge.finish_replay(&decoded.frame, &recorded) {
                        let _ =
                            send_reliable_writer_frame(&writer, &metrics, frame, "ledger conflict")
                                .await;
                    }
                }
                Err(response) => {
                    if terminal_claim.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    let result = ledger_refusal_result(&call, response, &identity.project_root);
                    let outgoing = if carrier {
                        super::wire::build_carrier_response_frame(
                            &decoded.frame,
                            None,
                            super::rich_ui::carrier::error_body(
                                result.response.data["code"].as_str().unwrap_or("unknown"),
                            ),
                        )
                    } else {
                        build_tool_response_frame(
                            decoded.frame.header.ver,
                            route,
                            decoded.frame.header.corr,
                            decoded.frame.header.flags,
                            &result,
                            identity.reply_policy(),
                        )
                    };
                    if let Ok(mut frame) = outgoing {
                        if edge.finish_waiting(&decoded.frame) {
                            frame = Self::cancelled_frame(&decoded.frame).unwrap().into();
                        }
                        let _ =
                            send_reliable_writer_frame(&writer, &metrics, frame, "ledger refusal")
                                .await;
                    }
                }
            }
        });
        Ok(())
    }

    fn replay(
        request: &subc_protocol::Frame,
        recorded: &crate::db::call_ledger::RecordedFrame,
    ) -> Result<subc_protocol::Frame, subc_protocol::FrameBuildError> {
        subc_protocol::Frame::build_with_version(
            request.header.ver,
            recorded.ty,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            recorded.body.clone(),
        )
    }

    /// Answers a custody request (`tool.withdraw`, `late_results`,
    /// `late_results.ack`) on a v1 route. The caller checks run here; the
    /// ledger read and any settlement run as one executor job on the route
    /// root's database connection, never on the frame loop. A withdraw that
    /// settles a held call also asks the frame loop, through the ready
    /// channel, to end that call's request with `not_started`.
    #[allow(clippy::too_many_arguments)]
    fn custody(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        op: &str,
        body: &Value,
        identity: super::RouteIdentity,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
    ) {
        use super::*;
        let request = decoded.frame;
        let writer = writer.clone();
        let metrics = metrics.clone();
        let mut custody = match custody_request(op, body, &identity) {
            Ok(custody) => custody,
            Err(error) => {
                tokio::spawn(async move {
                    let _ = send_provider_error(&writer, &metrics, &request, error).await;
                });
                return;
            }
        };
        let custodian = route_principal(&identity);
        let stamp = identity.scope.as_ref().map(ledger_scope);
        let claims = match &mut custody {
            Custody::Withdraw {
                key, waiter_digest, ..
            } if !self.has_live_key(key, None, &metrics.step_order) => {
                let pending = metrics
                    .step_order
                    .withdraw(key, &identity.root, stamp.as_ref());
                *waiter_digest = pending.first().map(|call| call.digest.clone());
                pending
            }
            _ => Vec::new(),
        };
        let effect = match &custody {
            Custody::Withdraw {
                key,
                waiter_digest: Some(digest),
                ..
            } => Some((key.clone(), digest.clone())),
            _ => None,
        };
        // A retransmission of the withdrawal must queue behind the durable
        // claim, on the same ledger lane as a retransmission of the tool.
        let ledger_lane = match &custody {
            Custody::Withdraw { key, .. } => metrics.step_order.withdrawing(&identity.root, key),
            _ => false,
        };
        let request_id = format!("{op}-{}-{}", request.header.channel, request.header.corr);
        let held_updates = identity.held_update;
        let (result_tx, result_rx) = oneshot::channel();
        let rx = executor.submit_async(
            identity.root.clone(),
            if ledger_lane {
                Lane::CallLedger
            } else {
                Lane::Mutating
            },
            request_id.clone(),
            Box::new(move |ctx| {
                let mut new_step_record = false;
                let result = run_custody(
                    ctx,
                    custody,
                    &custodian,
                    stamp.as_ref(),
                    &request_id,
                    held_updates,
                    &mut new_step_record,
                );
                let _ = result_tx.send((result, new_step_record));
                Response::success(request_id, json!({}))
            }),
        );
        let edge = self.clone();
        let op = op.to_owned();
        let executor = executor.clone();
        let custody_root = identity.root.clone();
        // Keep the frame charges until this task has answered custody. Any
        // attachments that need replay keep their charge in the ready queue.
        let mut completion = effect
            .as_ref()
            .map(|(key, _)| metrics.step_order.custody_completion(&custody_root, key));
        tokio::spawn(async move {
            let response = await_executor_response(rx, op.clone()).await;
            let (result, new_step_record) = result_rx.await.unwrap_or_else(|_| {
                (
                    Err(
                        ErrorBody::new("executor_failure", format!("{op} did not complete"))
                            .with_detail(response.data),
                    ),
                    false,
                )
            });
            let result = match result {
                Ok(CustodyReply {
                    kill_elsewhere: Some(kill),
                    withdrawn_key,
                    ..
                }) => kill_on_owning_root(&executor, custody_root, kill, &op)
                    .await
                    .map(|body| CustodyReply {
                        body,
                        withdrawn_key,
                        kill_elsewhere: None,
                    }),
                other => other,
            };
            match result {
                Ok(reply) => {
                    if let Some((key, digest)) = effect {
                        for claim in claims {
                            if new_step_record && claim.digest == digest {
                                let frame =
                                    step_order::not_started(&claim.request, &key, "withdrawn");
                                let _ = send_reliable_writer_frame(
                                    &writer,
                                    &metrics,
                                    frame,
                                    "withdrawn step call",
                                )
                                .await;
                            } else {
                                // A row won admission before the withdrawal transaction.
                                // Replay that row normally, including digest and scope checks.
                                completion
                                    .as_mut()
                                    .expect("step custody completion")
                                    .replay(claim);
                            }
                        }
                    }
                    if let Some(key) = reply.withdrawn_key {
                        edge.end_withdrawn_held_calls(&key, "withdrawn");
                    }
                    let body = match identity.reply_policy().project_custody_body(reply.body) {
                        Ok(body) => body,
                        Err(_) => {
                            let _ = send_provider_error(
                                &writer,
                                &metrics,
                                &request,
                                ErrorBody::new(
                                    "internal_error",
                                    "retained tool reply could not be decoded",
                                ),
                            )
                            .await;
                            return;
                        }
                    };
                    if let Ok(frame) = subc_protocol::Frame::build_with_version(
                        request.header.ver,
                        FrameType::Response,
                        request.header.flags,
                        request.header.channel,
                        request.header.epoch,
                        request.header.corr,
                        body,
                    ) {
                        let _ =
                            send_reliable_writer_frame(&writer, &metrics, frame, "custody reply")
                                .await;
                    }
                }
                Err(error) => {
                    for claim in claims {
                        let _ = send_provider_error(
                            &writer,
                            &metrics,
                            &claim.request.frame,
                            error.clone(),
                        )
                        .await;
                    }
                    let _ = send_provider_error(&writer, &metrics, &request, error).await;
                }
            }
        });
    }

    /// Answers a `tool.yield` on a v1 route (see `call_yield` for the
    /// contract it follows). Ordinary handoffs need only in-memory state.
    /// Restart holds are persisted off the frame loop before the final frame
    /// and acceptance are sent, so losing the runner cannot lose the result.
    fn call_yield(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        body: &Value,
        identity: &super::RouteIdentity,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
    ) {
        let pending = super::call_yield::parse_request(body)
            .ok()
            .and_then(|yielded| {
                self.admission_for_yield(
                    super::route_key(decoded.frame.header.channel, decoded.frame.header.epoch),
                    &Self::key(identity, &yielded.call_key),
                )
            });
        let Some(mut pending) = pending else {
            self.call_yield_ready(decoded, body, identity, executor, writer, metrics, false);
            return;
        };
        let edge = self.clone();
        let body = body.clone();
        let identity = identity.clone();
        let executor = executor.clone();
        let writer = writer.clone();
        let metrics = metrics.clone();
        let admission_deadline = tokio::time::Instant::now() + self.yield_admission_wait;
        tokio::spawn(async move {
            // Admission is asynchronous, so an immediately following yield can
            // arrive before the live call exists. Leave most of the five-second
            // reply budget for persisting and delivering the held reply.
            let live = *pending.borrow();
            if !live {
                let _ = tokio::time::timeout_at(admission_deadline, pending.changed()).await;
            }
            edge.call_yield_ready(
                decoded, &body, &identity, &executor, &writer, &metrics, true,
            );
        });
    }

    fn admission_for_yield(
        &self,
        route: super::RouteChannel,
        key: &crate::db::call_ledger::Key,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        if self
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|((call_route, _), call)| *call_route == route && call.key == *key)
        {
            return None;
        }
        // The watch retains transitions even when admission finishes before
        // the new waiter is first polled. Do not hold calls and received together.
        self.received
            .lock()
            .unwrap()
            .iter()
            .find_map(|((call_route, _), wait)| {
                (*call_route == route && wait.key == *key && !*wait.live.borrow())
                    .then(|| wait.live.subscribe())
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn call_yield_ready(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        body: &Value,
        identity: &super::RouteIdentity,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
        received_during_admission: bool,
    ) {
        use super::call_yield::{NotYieldable, YieldAnswer, YieldableTool};
        let request = decoded.frame;
        let writer = writer.clone();
        let metrics = metrics.clone();
        let yielded = match super::call_yield::parse_request(body) {
            Ok(yielded) => yielded,
            Err(error) => {
                tokio::spawn(async move {
                    let _ = super::send_provider_error(&writer, &metrics, &request, error).await;
                });
                return;
            }
        };
        let route = super::route_key(request.header.channel, request.header.epoch);
        // Calls are recorded under the route's attested carrier, so this key
        // finds only the caller's own calls.
        let key = Self::key(identity, &yielded.call_key);
        let restart = yielded.reason == super::call_yield::RUNNER_RESTART;
        let handoff = matches!(
            yielded.reason.as_str(),
            super::call_yield::PERSON_MESSAGE | super::call_yield::URGENT_NOTICE
        );
        let mut handed_back = None;
        let mut held_watch = None;
        let answer = {
            let mut calls = self.calls.lock().unwrap();
            match calls.iter_mut().find(|((call_route, _), call)| {
                *call_route == route
                    && call.key == key
                    && !call.detached
                    && call.withdrawn.is_none()
            }) {
                None if received_during_admission => {
                    YieldAnswer::NotYieldable(NotYieldable::NotWaiting)
                }
                None => YieldAnswer::UnknownCall,
                // A restart-held call can only be released through the ledger.
                Some((_, call)) if call.yielded => YieldAnswer::UnknownCall,
                Some((&(_, corr), call)) => {
                    let refusal = if identity.call_yield && !restart && !handoff {
                        Some(NotYieldable::Reason)
                    } else if restart {
                        super::call_yield::restart_route_refusal(identity)
                    } else {
                        super::call_yield::route_refusal(identity)
                    };
                    let decision = if let Some(refusal) = refusal {
                        Err(refusal)
                    } else {
                        match call.yieldable {
                            None => Err(NotYieldable::Tool),
                            Some(YieldableTool::Bash) => metrics
                                .held_bash_calls
                                .claim_for_yield(route, corr, restart)
                                .map(|target| handed_back = Some((corr, target))),
                            Some(YieldableTool::BashWatch) if restart => metrics
                                .watch_yields
                                .waiting(route, corr)
                                .filter(|signal| super::call_yield::watch_can_hold(signal))
                                .map(|signal| held_watch = Some((corr, signal)))
                                .ok_or(NotYieldable::NotWaiting),
                            Some(YieldableTool::BashWatch) => {
                                if metrics.watch_yields.request(route, corr) {
                                    Ok(())
                                } else {
                                    Err(NotYieldable::NotWaiting)
                                }
                            }
                        }
                    };
                    match decision {
                        Ok(()) => {
                            call.yielded = true;
                            YieldAnswer::Accepted
                        }
                        Err(reason) => YieldAnswer::NotYieldable(reason),
                    }
                }
            }
        };
        let identity = identity.clone();
        let executor = executor.clone();
        tokio::spawn(async move {
            let mut answer = answer;
            if answer == YieldAnswer::UnknownCall && identity.held_release && !restart {
                answer = super::held_release::try_release(
                    executor,
                    identity.clone(),
                    metrics.clone(),
                    key.clone(),
                    handoff,
                )
                .await;
            }
            if let Some((corr, signal)) = held_watch {
                match super::call_yield::hold_watch(
                    metrics.clone(),
                    signal,
                    key,
                    &identity,
                    route,
                    corr,
                    request.header.ver,
                    request.header.flags,
                )
                .await
                {
                    Ok(Some(frame)) => {
                        let _ = super::send_reliable_writer_frame(
                            &writer,
                            &metrics,
                            frame,
                            "yielded watch hold",
                        )
                        .await;
                    }
                    Ok(None) => {
                        answer = YieldAnswer::NotYieldable(NotYieldable::NotWaiting);
                    }
                    Err(error) => {
                        log::warn!("runner restart watch hold failed: {error}");
                        answer = YieldAnswer::NotYieldable(NotYieldable::NotWaiting);
                    }
                }
            }
            if let Some((corr, target)) = handed_back {
                if let Err(error) = super::bash::answer_yielded_bash_call(
                    &writer, &identity, &metrics, route, corr, target, restart,
                )
                .await
                {
                    log::warn!("subc attach: handed-back bash call could not be answered: {error}");
                }
            }
            log::info!(
                "subc attach: tool.yield on route {route} corr={} for call key {:?} (reason {}): {}",
                request.header.corr,
                yielded.call_key,
                yielded.reason,
                answer.body()
            );
            let body = serde_json::to_vec(&answer.body()).expect("yield answers are JSON");
            match subc_protocol::Frame::build_with_version(
                request.header.ver,
                subc_protocol::FrameType::Response,
                request.header.flags,
                request.header.channel,
                request.header.epoch,
                request.header.corr,
                body,
            ) {
                Ok(frame) => {
                    let _ =
                        super::send_reliable_writer_frame(&writer, &metrics, frame, "yield answer")
                            .await;
                }
                Err(error) => log::warn!("subc attach: tool.yield answer not built: {error}"),
            }
        });
    }

    /// Hands the frame loop one `Cancel`-typed frame per live request of the
    /// withdrawn call. The frame loop removes the call's pending question
    /// and answers the request `not_started`; a request whose question is not
    /// filed yet is marked, and answered when the frame loop reaches it.
    fn end_withdrawn_held_calls(&self, key: &crate::db::call_ledger::Key, reason: &'static str) {
        let requests: Vec<_> = self
            .calls
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(_, call)| &call.key == key)
            .map(|(request, call)| {
                call.withdrawn = Some(reason);
                *request
            })
            .collect();
        super::rich_ui::display::person_answered(key);
        super::rich_ui::display::reply(key, false, true, Some("cancelled"));
        for (route, corr) in requests {
            match subc_protocol::Frame::build(
                subc_protocol::FrameType::Cancel,
                super::control_flags(),
                route.channel,
                route.epoch,
                corr,
                Vec::new(),
            ) {
                Ok(frame) => {
                    let _ = self.ready.send(super::DecodedFrame {
                        frame,
                        phase_trace: crate::run_tool_call::PhaseTrace::new(
                            std::time::Instant::now(),
                        ),
                        parsed_body: Default::default(),
                        confinement: None,
                        launch_restore: None,
                        codemode_policies: None,
                    });
                }
                Err(error) => log::warn!("withdrawn call could not be ended: {error}"),
            }
        }
    }

    /// Remove permission questions as tool.withdraw does, but preserve
    /// scope_ended: the scope ended, not the caller's decision to withdraw.
    pub(super) fn scope_ended(&self, keys: &[crate::db::call_ledger::Key]) {
        for key in keys {
            self.end_withdrawn_held_calls(key, "scope_ended");
        }
    }

    #[cfg(test)]
    pub(super) fn unrouted_shells(
        &self,
        routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
    ) -> std::collections::HashSet<super::RouteChannel> {
        // Policy waits own their own cancellation. Forget only their key
        // observations when a route retires, without taking over any replies.
        self.received
            .lock()
            .unwrap()
            .retain(|(route, _), _| routes.contains_key(route));
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|((route, _), call)| {
                call.shell && !call.detached && !routes.contains_key(route)
            })
            .map(|((route, _), _)| *route)
            .collect()
    }

    /// Marks a held request withdrawn before its question was filed. Returns
    /// false when the request already ended.
    pub(super) fn mark_withdrawn(&self, route: super::RouteChannel, corr: u64) -> bool {
        self.mark_not_started(route, corr, "withdrawn")
    }

    pub(super) fn mark_not_started(
        &self,
        route: super::RouteChannel,
        corr: u64,
        reason: &'static str,
    ) -> bool {
        match self.calls.lock().unwrap().get_mut(&(route, corr)) {
            Some(call) => {
                call.withdrawn.get_or_insert(reason);
                true
            }
            None => false,
        }
    }

    /// Whether a `tool.withdraw` settled this admitted request's call.
    pub(super) fn is_withdrawn(&self, request: &subc_protocol::Frame) -> bool {
        self.calls
            .lock()
            .unwrap()
            .get(&(
                super::route_key(request.header.channel, request.header.epoch),
                request.header.corr,
            ))
            .is_some_and(|call| call.withdrawn.is_some())
    }

    /// The terminal frame of a held request whose call was withdrawn before
    /// it dispatched, byte-identical to the frame recorded on its row.
    pub(super) fn withdrawn_frame(
        &self,
        route: super::RouteChannel,
        corr: u64,
        ver: u8,
        flags: subc_protocol::Flags,
    ) -> Option<Result<subc_protocol::Frame, subc_protocol::FrameBuildError>> {
        let (key, reason) = {
            let calls = self.calls.lock().unwrap();
            let call = calls.get(&(route, corr))?;
            (call.key.clone(), call.withdrawn.unwrap_or("withdrawn"))
        };
        let recorded = crate::db::call_ledger::not_started(&key, reason);
        Some(subc_protocol::Frame::build_with_version(
            ver,
            recorded.ty,
            flags,
            route.channel,
            route.epoch,
            corr,
            recorded.body,
        ))
    }

    /// Pending admission and attached repeats do not belong to the tool's
    /// executor job. Cancelling one attachment must not settle the shared row.
    pub(super) fn cancel(&self, route: super::RouteChannel, corr: u64) -> bool {
        let waiting = self.waiting.lock().unwrap();
        if let Some(signal) = waiting.get(&(route, corr)) {
            signal.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// The connection is gone, so no request is answered. Admitted calls that
    /// were never dispatched are settled `not_started`, as module drain does,
    /// so they are not later reported as having run with an unknown outcome.
    pub(super) fn close(&self) {
        self.received.lock().unwrap().clear();
        for (key, mut wait) in self.waiting.lock().unwrap().drain() {
            self.retire_wait(key, &mut wait);
        }
    }

    pub(super) fn has_waiting(&self, request: &subc_protocol::Frame) -> bool {
        self.waiting.lock().unwrap().contains_key(&(
            super::route_key(request.header.channel, request.header.epoch),
            request.header.corr,
        ))
    }

    pub(super) fn held_since(&self) -> Vec<std::time::Instant> {
        self.waiting
            .lock()
            .unwrap()
            .values()
            .map(|wait| wait.admission.held_since)
            .collect()
    }

    pub(super) fn drain_for_module_drain(
        &self,
    ) -> Result<Vec<subc_protocol::Frame>, super::SubcError> {
        let mut frames = Vec::new();
        for (key, mut wait) in self.waiting.lock().unwrap().drain() {
            if self.retire_wait(key, &mut wait) {
                frames.push(wait.admission.draining_frame()?);
            }
        }
        Ok(frames)
    }

    pub fn finish_waiting(&self, request: &subc_protocol::Frame) -> bool {
        let key = (
            super::route_key(request.header.channel, request.header.epoch),
            request.header.corr,
        );
        self.received.lock().unwrap().remove(&key);
        self.waiting
            .lock()
            .unwrap()
            .remove(&key)
            .is_some_and(|mut wait| {
                let cancelled = wait.cancel.is_cancelled();
                if cancelled {
                    self.retire_wait(key, &mut wait);
                }
                cancelled
            })
    }

    fn cancelled_frame(
        request: &subc_protocol::Frame,
    ) -> Result<subc_protocol::Frame, super::SubcError> {
        super::build_error_frame(
            request.header.ver,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            request.header.flags,
            "cancelled",
            "request cancelled",
        )
    }

    fn finish_replay(
        &self,
        request: &subc_protocol::Frame,
        recorded: &crate::db::call_ledger::RecordedFrame,
    ) -> Result<subc_protocol::Frame, super::SubcError> {
        if self.finish_waiting(request) {
            Self::cancelled_frame(request)
        } else {
            Self::replay(request, recorded).map_err(super::SubcError::FrameBuild)
        }
    }

    pub(super) fn authorize(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        asks: &std::collections::HashMap<super::ReverseCorrKey, super::PendingBashAsk>,
        executor: &std::sync::Arc<crate::context::Executor>,
    ) -> Result<(), super::DecodedFrame> {
        use super::*;
        use crate::db::call_ledger::{self as ledger, State};
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        if decoded.frame.header.ty != FrameType::Response
            || !bash_elicitation_reply_is_allow(&decoded.frame.body)
        {
            return Err(decoded);
        };
        let ask_key = ReverseCorrKey {
            route,
            corr: decoded.frame.header.corr,
        };
        let Some(ask) = asks.get(&ask_key) else {
            return Err(decoded);
        };
        let (root, key) = {
            let calls = self.calls.lock().unwrap();
            let Some(call) = calls.get(&(route, ask.tool_corr)) else {
                return Err(decoded);
            };
            (call.root.clone(), call.key.clone())
        };
        super::rich_ui::display::person_answered(&key);
        // Ignore duplicate allow replies while the first database update runs.
        // A duplicate's failed transition must not consume the permission entry
        // before the first update can release its authorized reply.
        if !self.authorizing.lock().unwrap().insert(ask_key) {
            return Ok(());
        }
        let edge = self.clone();
        let rx = executor.submit_async(
            root,
            Lane::Mutating,
            "ledger-authorize".into(),
            Box::new(move |ctx| {
                let authorization = (|| {
                    let db = ctx
                        .db()
                        .ok_or_else(|| "Call ledger is unavailable".to_owned())?;
                    let conn = db
                        .lock()
                        .map_err(|_| "Call ledger database mutex is poisoned".to_owned())?;
                    let authorized =
                        ledger::transition(&conn, &key, State::Prepared, State::Authorized)
                            .map_err(|error| error.to_string())?;
                    if !authorized {
                        return Ok(false);
                    }
                    ledger::transition(&conn, &key, State::Authorized, State::DispatchStarted)
                        .map_err(|error| error.to_string())
                })();
                match authorization {
                    Ok(true) => Response::success("ledger-authorize", json!({"allowed":true})),
                    result => Response::error(
                        "ledger-authorize",
                        "database_unavailable",
                        match result {
                            Err(error) => error,
                            _ => "Durable authorization transition was not applied".to_owned(),
                        },
                    ),
                }
            }),
        );
        tokio::spawn(async move {
            let response = await_executor_response(rx, "ledger-authorize".into()).await;
            let mut decoded = decoded;
            if response.data["allowed"] != true {
                log::warn!(
                    "call ledger authorization failed channel={} epoch={} corr={}: {}",
                    route.channel,
                    route.epoch,
                    ask_key.corr,
                    response.data
                );
                decoded.frame = build_error_frame(
                    decoded.frame.header.ver,
                    route.channel,
                    route.epoch,
                    ask_key.corr,
                    decoded.frame.header.flags,
                    "database_unavailable",
                    AUTHORIZATION_FAILURE_MESSAGE,
                )
                .expect("bounded authorization failure uses a valid ask header");
                decoded.parsed_body = Default::default();
            }
            let _ = edge.ready.send(decoded);
            edge.authorizing.lock().unwrap().remove(&ask_key);
        });
        Ok(())
    }

    pub fn proxy(
        self: &std::sync::Arc<Self>,
        actual: super::WriterSender,
        executor: std::sync::Arc<crate::context::Executor>,
        metrics: std::sync::Arc<super::DispatchPathMetrics>,
    ) -> (super::WriterSender, tokio::task::JoinHandle<()>) {
        use super::*;
        use crate::db::call_ledger::{self as ledger, RecordedFrame, State};
        let (sender, mut receiver) = mpsc::channel::<WriterFrame>(WRITER_QUEUE_CAPACITY);
        let edge = self.clone();
        let order = std::sync::Arc::new(route_order::RouteOrder::default());
        let task = tokio::spawn(async move {
            while let Some(mut outgoing) = receiver.recv().await {
                let route = route_key(outgoing.header.channel, outgoing.header.epoch);
                let corr = outgoing.header.corr;
                let terminal = matches!(
                    outgoing.header.ty,
                    FrameType::Response | FrameType::Error | FrameType::StreamEnd
                );
                if terminal {
                    edge.received.lock().unwrap().remove(&(route, corr));
                }
                // Each body is parsed at most once, and only when needed.
                let mut parsed = None;
                let hold = held_mark(&outgoing, &mut parsed);
                if terminal && hold.is_none() && !outgoing.held_reply {
                    metrics.step_order.terminal_reply(route, corr);
                }
                let call = match &hold {
                    Some(hold) => {
                        outgoing.held_reply = true;
                        let mut calls = edge.calls.lock().unwrap();
                        if let Some(call) = calls.get(&(route, corr)) {
                            super::rich_ui::display::reply(
                                &call.key,
                                true,
                                false,
                                Some(&hold.reason),
                            );
                        }
                        if hold.reason == "running" && !hold.yielded {
                            calls.remove(&(route, corr));
                        } else if let Some(call) = calls.get_mut(&(route, corr)) {
                            call.detached = true;
                        }
                        None
                    }
                    None if terminal => edge.calls.lock().unwrap().remove(&(route, corr)),
                    None => None,
                };
                let Some(mut call) = call else {
                    // A route's Goodbye, and frames after it, may wait behind
                    // the route's terminals that are still settling.
                    let Some(outgoing) = order.admit(route, outgoing) else {
                        continue;
                    };
                    if actual.send(outgoing).await.is_err() {
                        break;
                    }
                    continue;
                };
                if outgoing.header.ty == FrameType::Error
                    && proxy_body(&mut parsed, &outgoing.body)["code"] == "detached"
                {
                    // ERROR detached ends the waiting request, not the running
                    // command. A terminal task write will record its real result.
                    // The job is a writer, so it waits for the root's reads: it
                    // runs off this loop, and the frame follows once it is done.
                    let ticket = order.reserve(route);
                    let rx = executor.submit_async(
                        call.root,
                        Lane::Mutating,
                        "ledger-detach".into(),
                        Box::new(move |ctx| {
                            detach_shell_row(ctx, &call.key);
                            Response::success("ledger-detach", json!({}))
                        }),
                    );
                    let (actual, order) = (actual.clone(), order.clone());
                    tokio::spawn(async move {
                        let _ = await_executor_response(rx, "ledger-detach".into()).await;
                        order.complete(ticket, Some(outgoing), &actual).await;
                    });
                    continue;
                }
                let display_result = proxy_body(&mut parsed, &outgoing.body);
                super::rich_ui::display::reply(
                    &call.key,
                    false,
                    outgoing.header.ty == FrameType::Error || display_result["isError"] == true,
                    display_result["code"]
                        .as_str()
                        .or_else(|| display_result["errorCode"].as_str()),
                );
                let actual = actual.clone();
                let detached = call.detached;
                // Save the complete tool-result data before projecting the
                // outgoing frame for a detached held call's terminal body.
                let (mut tool_body_for_job, projection_error) =
                    match outgoing.tool_result_source_for_retention() {
                        Ok(body) => (body, None),
                        Err(error) => (None, Some(error.to_string())),
                    };
                let mut record_for_job = None;
                if detached {
                    if let Err(error) = outgoing.project_tool_result() {
                        // Nothing is sent: the request was already answered.
                        // The row still settles, or its late result is never
                        // published and the call later reads as unknown.
                        log::warn!("held terminal projection failed: {error}");
                        record_for_job = Some(ledger::unknown_held_result());
                        tool_body_for_job = None;
                    }
                }
                let record_for_job = record_for_job.unwrap_or_else(|| RecordedFrame {
                    ty: outgoing.header.ty,
                    body: copy_terminal_body(&outgoing.body),
                });
                // A detached call's request was already answered, so it has
                // no frame for the route to wait for.
                let ticket = (!detached).then(|| order.reserve(route));
                let order = order.clone();
                // The reply is held until this settlement commits. On the
                // call-ledger lane it does not wait for the root's reads,
                // maintenance or a running writer.
                let detach_ready = call.detach_ready.take();
                let executor = executor.clone();
                let submit =
                    move || {
                        executor.submit_async(
                            call.root.clone(),
                            Lane::CallLedger,
                            "ledger-settle".into(),
                            Box::new(move |ctx| {
                                if let Some(error) = projection_error {
                                    return Response::error(
                                        "ledger-settle",
                                        "database_unavailable",
                                        error,
                                    );
                                }
                                let Some(db) = ctx.db() else {
                                    return Response::error(
                                        "ledger-settle",
                                        "database_unavailable",
                                        "Call ledger is unavailable",
                                    );
                                };
                                let Ok(conn) = db.lock() else {
                                    return Response::error(
                                        "ledger-settle",
                                        "database_unavailable",
                                        "Call ledger database mutex is poisoned",
                                    );
                                };
                                let row = ledger::get(&conn, &call.key).ok().flatten();
                                let not_started = call.withdrawn == Some("cancelled");
                                let reason = row
                                    .as_ref()
                                    .filter(|row| row.state == State::Prepared && !detached)
                                    .map(|_| {
                                        if not_started {
                                            "cancelled"
                                        } else if std::time::Instant::now() >= call.expires_at {
                                            "expired"
                                        } else {
                                            "denied"
                                        }
                                    });
                                let inferred = ledger::outcome(&record_for_job);
                                let reason = if not_started {
                                    Some("cancelled")
                                } else {
                                    reason
                                };
                                let outcome = if not_started {
                                    "not_started".into()
                                } else if reason.is_some() {
                                    "bash_denied_untrusted".into()
                                } else if record_for_job.ty == FrameType::Response
                                    && inferred == "unknown"
                                {
                                    row.and_then(|row| row.outcome)
                                        .filter(|outcome| outcome != "ok")
                                        .unwrap_or(inferred)
                                } else {
                                    inferred
                                };
                                match ledger::settle_with_tool_result_source(
                                    &conn,
                                    &call.key,
                                    &record_for_job,
                                    &outcome,
                                    reason,
                                    ledger::now_ms(),
                                    tool_body_for_job.as_deref(),
                                ) {
                                    Ok(true) => {}
                                    Ok(false)
                                        if ledger::get_for_replay(&conn, &call.key)
                                            .ok()
                                            .flatten()
                                            .is_some_and(|row| {
                                                // The original route already got a held reply.
                                                // If the ledger has settled, that late result wins
                                                // and the frame from the old wait is obsolete.
                                                (detached && row.state == State::Settled)
                                                    || (row.tool_result_source.as_deref()
                                                        == tool_body_for_job.as_deref()
                                                        && row.frame.is_some_and(|frame| {
                                                            frame.ty == record_for_job.ty
                                                                && frame.body == record_for_job.body
                                                        }))
                                            }) => {}
                                    result => return Response::error(
                                        "ledger-settle",
                                        "database_unavailable",
                                        match result {
                                            Err(error) => error.to_string(),
                                            _ => "Call ledger did not retain this terminal result"
                                                .to_owned(),
                                        },
                                    ),
                                }
                                Response::success("ledger-settle", json!({}))
                            }),
                        )
                    };
                let (rx, delayed) = match detach_ready {
                    Some(receipt) => (None, Some((receipt, submit))),
                    None => (Some(submit()), None),
                };
                tokio::spawn(async move {
                    let rx = match delayed {
                        Some((receipt, submit)) => {
                            let _ = receipt.await;
                            submit()
                        }
                        None => rx.expect("an attached settlement was already submitted"),
                    };
                    let settled = await_executor_response(rx, "ledger-settle".into()).await;
                    if !settled.success {
                        log::warn!(
                            "call ledger settlement failed channel={} epoch={} corr={}: {}",
                            outgoing.header.channel,
                            outgoing.header.epoch,
                            outgoing.header.corr,
                            settled.data
                        );
                        outgoing.frame = uncertain_settlement_frame(&outgoing);
                    }
                    if let Some(ticket) = ticket {
                        order.complete(ticket, Some(outgoing), &actual).await;
                    }
                });
            }
        });
        (sender, task)
    }
}

fn detach_shell_row(ctx: &crate::context::AppContext, key: &crate::db::call_ledger::Key) {
    let task = ctx.db().and_then(|db| {
        let conn = db.lock().ok()?;
        // recovered=1 makes terminal task writes record the call's result
        // instead of waiting for an attached reply. A detach needs that same
        // behavior as restart recovery, since the command keeps running.
        if let Err(error) = conn.execute("UPDATE call_ledger SET recovered=1 WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted'", rusqlite::params![key.carrier, key.call_key]) {
            log::warn!("call ledger detach failed: {error}");
            return None;
        }
        crate::db::call_ledger::get(&conn, key).ok().flatten()?.task_id
    });
    if let Some(task) = task {
        ctx.bash_background()
            .capture_display_reply(&json!({"task_id":task,"status":"running"}));
        super::rich_ui::display::reply(key, true, false, Some("running"));
        ctx.bash_background().settle_detached_call(&task);
    }
}

pub(super) const AUTHORIZATION_FAILURE_MESSAGE: &str =
    "Authorization could not be durably recorded; the command was not started.";

const SETTLEMENT_RESULT_EXCERPT_BYTES: usize = 8192;

fn uncertain_settlement_frame(original: &super::WriterFrame) -> subc_protocol::Frame {
    // Preserve existing excerpts except where the receiving runner is entitled
    // only to the model-facing projection, not the retained structured result.
    let body = original.settlement_error_body();
    let prefix_len = body.len().min(SETTLEMENT_RESULT_EXCERPT_BYTES);
    let prefix = String::from_utf8_lossy(&body[..prefix_len]);
    let end = prefix.floor_char_boundary(SETTLEMENT_RESULT_EXCERPT_BYTES);
    let truncated = prefix_len < body.len() || end < prefix.len();
    super::build_error_frame_with_detail(original.header.ver, original.header.channel,
        original.header.epoch, original.header.corr, original.header.flags,
        "outcome_unknown",
        "The request produced a terminal result, but AFT could not confirm that it was durably recorded. Its durable outcome is uncertain; replay is not guaranteed.",
        json!({"original_result_excerpt": &prefix[..end], "original_result_truncated": truncated}),
    ).expect("bounded settlement error uses a valid terminal header")
}

fn ledger_refusal_result(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    response: crate::protocol::Response,
    project_root: &std::path::Path,
) -> crate::run_tool_call::ToolCallResult {
    let context = crate::subc_format::FormatContext::from_tool_call(
        &call.name,
        &call.arguments,
        project_root,
    );
    crate::run_tool_call::ToolCallResult {
        text: crate::subc_format::format_response_with_context(&call.name, &response, &context),
        response,
    }
}

/// The tools whose file argument the catalog once advertised as `filePath`.
/// It now advertises the canonical `path`, but a runner keeps the catalog its
/// session started with, so those sessions still send `filePath`.
const LEGACY_FILE_PATH_TOOLS: [&str; 3] = ["read", "write", "edit"];

/// A call's arguments as admission checks them: for a tool in
/// [`LEGACY_FILE_PATH_TOOLS`], `filePath` is read as `path` (the command
/// itself still accepts both spellings). Sending both is refused by name
/// rather than picking one. `None` means the arguments are checked as sent.
fn legacy_file_path_arguments(
    name: &str,
    arguments: &serde_json::Map<String, Value>,
) -> Result<Option<Value>, ErrorBody> {
    if !LEGACY_FILE_PATH_TOOLS.contains(&name) || !arguments.contains_key("filePath") {
        return Ok(None);
    }
    if arguments.contains_key("path") {
        return Err(ErrorBody::new(
            errors::INVALID_REQUEST,
            "both `path` and `filePath` were sent; they name the same argument, so send only `path`",
        )
        .with_detail(json!({"field": "filePath", "conflicts_with": "path"})));
    }
    Ok(Some(Value::Object(
        arguments
            .iter()
            .map(|(key, value)| {
                let key = if key == "filePath" { "path" } else { key };
                (key.to_string(), value.clone())
            })
            .collect(),
    )))
}

/// The schema digests a [`LEGACY_FILE_PATH_TOOLS`] tool had while its catalog
/// advertised `filePath`: the served schemas with `path` renamed back. A
/// schema pin taken from that older catalog stays valid, because admission
/// accepts `filePath` and the command behaves the same.
pub fn legacy_file_path_digests(name: &str) -> &'static [String] {
    static DIGESTS: LazyLock<HashMap<&'static str, Vec<String>>> = LazyLock::new(|| {
        LEGACY_FILE_PATH_TOOLS
            .iter()
            .map(|name| {
                let served = served_tools(CatalogPreset::Worker)
                    .iter()
                    .find(|tool| tool.catalog.name == *name)
                    .expect("every legacy filePath tool is served");
                let digests = [Some(&served.catalog), served.with_ref.as_ref()]
                    .into_iter()
                    .flatten()
                    .map(|tool| {
                        let mut schema = tool.input_schema.clone();
                        let object = schema.as_object_mut().expect("tool schemas are objects");
                        if let Some(Value::Object(properties)) = object.get_mut("properties") {
                            *properties = std::mem::take(properties)
                                .into_iter()
                                .map(|(key, value)| {
                                    let key = if key == "path" {
                                        "filePath".into()
                                    } else {
                                        key
                                    };
                                    (key, value)
                                })
                                .collect();
                        }
                        if let Some(Value::Array(required)) = object.get_mut("required") {
                            for entry in required {
                                if entry == "path" {
                                    *entry = json!("filePath");
                                }
                            }
                        }
                        schema_digest(&schema).expect("embedded schema has a structural digest")
                    })
                    .collect();
                (*name, digests)
            })
            .collect()
    });
    DIGESTS.get(name).map_or(&[], Vec::as_slice)
}

fn native_completion_ack(name: &str) -> bool {
    // Transport bookkeeping reuses the native handler, never the model catalog
    // or its schemas. Keep this exception narrower than the plumbing allowlist.
    name == "bash_ack_completions" && super::is_subc_native_plumbing_tool(name)
}

pub fn unserved_argument(
    tool: &str,
    key: &str,
    properties: &serde_json::Map<String, Value>,
) -> ErrorBody {
    let display = match key.char_indices().nth(80) {
        Some((end, _)) => format!("{:?}…", &key[..end]),
        None => format!("{key:?}"),
    };
    let mut message = format!("Argument {display} is not in the served schema");
    let mut served: Vec<&str> = properties
        .iter()
        .filter(|(_, property)| property["x-ck-audience"] != "host")
        .map(|(name, _)| name.as_str())
        .collect();
    if matches!((tool, key), ("bash_status", "stdoutOffset")) && served.contains(&"outputOffset") {
        message.push_str("; use \"outputOffset\".");
    } else {
        message.push('.');
        if (1..=12).contains(&served.len()) {
            served.sort_unstable();
            message.push_str(" Served arguments: ");
            message.push_str(&served.join(", "));
            message.push('.');
        }
    }
    errors::invalid_request(key, message)
}

/// [`admit`] for a call whose role is already resolved.
pub fn admit_as(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    role: CallerRole,
    hashline_route: bool,
) -> Result<(), ErrorBody> {
    let retired_status = versions::accepts_retired_status_pin(call);
    admit_role_name(
        &call.name,
        disabled,
        powershell_available,
        session,
        trusted,
        role,
        retired_status,
    )?;
    if retired_status {
        // The old status schema accepted an empty object and no other arguments.
        let arguments = call
            .arguments
            .as_object()
            .ok_or_else(|| errors::invalid_request("arguments", "arguments must be an object"))?;
        if let Some(key) = arguments.keys().next() {
            return Err(unserved_argument(&call.name, key, &serde_json::Map::new()));
        }
        return Ok(());
    }
    if native_completion_ack(&call.name) {
        return Ok(());
    }
    admit_arguments_for(call, role, true, hashline_route)
}

/// Role admission is separate from served-argument validation because carrier
/// bindings and operation arguments are translated only after task ownership.
pub(super) fn admit_role_name(
    name: &str,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    role: CallerRole,
    retired_status: bool,
) -> Result<(), ErrorBody> {
    if !retired_status
        && !native_completion_ack(name)
        && !METADATA
            .iter()
            .chain(PRESET_ONLY_METADATA)
            .any(|(tool, _, _)| *tool == name)
    {
        return Err(errors::unknown_tool(name));
    }
    if role == CallerRole::Reader && !READER_TOOLS.contains(&name) {
        return Err(ErrorBody::new(
            errors::UNKNOWN_TOOL,
            format!("tool {:?} is not served by the \"reader\" preset", name),
        )
        .with_detail(json!({"tool": name, "preset": CatalogPreset::Reader.name()})));
    }
    if crate::tool_gate::refusal_by_name("v1-admission", name, disabled).is_some() {
        return Err(errors::tool_disabled(name));
    }
    if name == "powershell" && !powershell_available {
        return Err(
            ErrorBody::new(errors::TOOL_UNAVAILABLE, "PowerShell is not available")
                .with_detail(json!({"tool": name, "reason": "under_review"})),
        );
    }
    if session.is_empty() {
        return Err(errors::invalid_request(
            "session",
            "v1 execution requires a bound session",
        ));
    }
    if let Some(error) = shell_capability_refusal(name, trusted) {
        return Err(error);
    }
    Ok(())
}

pub(super) fn admit_arguments(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    role: CallerRole,
    check_pin: bool,
) -> Result<(), ErrorBody> {
    admit_arguments_for(call, role, check_pin, false)
}

/// [`admit_arguments`] for a route whose head catalog may have served the
/// hashline `edit` when `hashline_route`. Which arm it served is recorded in
/// aft.db (see [`record_runner_head_edit_mode`]), which admission runs too
/// early to read, so a head's `edit` call is checked against the arm it
/// takes: the hashline arm for a call pinned to that arm, or an unpinned call
/// with a `patch`, and the standard arm otherwise. The call is decoded with
/// the recorded grammar when it runs (see `run_tool_call::prepare_tool_call`),
/// which refuses the other arm.
fn admit_arguments_for(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    role: CallerRole,
    check_pin: bool,
    hashline_route: bool,
) -> Result<(), ErrorBody> {
    let hashline_edit = hashline_route
        && role == CallerRole::Head
        && call.name == "edit"
        && versions::takes_hashline_arm(call);
    // The worker preset serves every head tool plus the preset-only ones, so
    // its catalog holds the served schema of every admitted name.
    let served = if hashline_edit {
        &RUNNER_HEAD_TOOLS.hashline_edit
    } else {
        served_tools(CatalogPreset::Worker)
            .iter()
            .find(|tool| tool.catalog.name == call.name)
            .expect("admitted tool has a schema")
    };
    // A bash call is checked against the schema with `runon`: whether the
    // session may run remotely is decided when the call runs, by name. A
    // read, outline or zoom call is checked against the schema with `ref` the
    // same way; the command refuses `ref` while `revision_reads` is off.
    let tool = served
        .with_runon
        .as_ref()
        .or(served.with_ref.as_ref())
        .unwrap_or(&served.catalog);
    if let Some(encoded) = call.schema_pin.as_ref().filter(|_| check_pin) {
        versions::admit_pin(call, encoded, role, served, tool, hashline_edit)?;
    }
    let arguments = call
        .arguments
        .as_object()
        .ok_or_else(|| errors::invalid_request("arguments", "arguments must be an object"))?;
    let properties = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("embedded schemas have properties");
    let legacy = if call.name == "zoom" {
        // Keep the existing refusal for mixed batch and top-level forms, even
        // though the translator can combine them into a single batch.
        if arguments.contains_key("batch") {
            if let Some(key) = arguments.keys().find(|key| !properties.contains_key(*key)) {
                return Err(unserved_argument(&call.name, key, properties));
            }
        }
        // Legacy zoom spellings are runtime aliases, not catalog properties.
        // Check a normalized copy; dispatch still translates the original call.
        let mut normalized = arguments.clone();
        crate::subc_translate::normalize_zoom_aliases(&mut normalized)
            .map_err(|error| errors::invalid_request("arguments", error.message))?;
        Some(Value::Object(normalized))
    } else {
        legacy_file_path_arguments(&call.name, arguments)?
    };
    let (arguments, checked) = match &legacy {
        Some(renamed) => (
            renamed
                .as_object()
                .expect("renamed arguments are an object"),
            renamed,
        ),
        None => (arguments, &call.arguments),
    };
    for key in arguments.keys() {
        if !properties.contains_key(key) {
            return Err(unserved_argument(&call.name, key, properties));
        }
        if properties[key].get("x-ck-audience").and_then(Value::as_str) == Some("host") {
            return Err(errors::invalid_request(key, "host-only argument"));
        }
    }
    prepare_admission();
    let validator = served
        .validator
        .get()
        .expect("admission preparation compiles every served schema");
    if let Some(error) = validator.iter_errors(checked).next() {
        let field = error.instance_path.to_string();
        return Err(errors::invalid_request(
            if field.is_empty() {
                "arguments"
            } else {
                field.trim_start_matches('/')
            },
            error.to_string(),
        ));
    }
    Ok(())
}

/// The role a tool call runs under. It decides everything the core words or
/// bounds differently for a delegated worker: the worker wait cap on a
/// blocking bash call, the hand-back and promotion wording, the repeat
/// breaker's advice and the kill-deadline sentence (all of which read
/// [`CallerRole::is_worker`]), and, for `Reader`, which tools a call may use.
///
/// Without a preset, a legacy route takes it from the `worker_session` flag the
/// AFT plugins set beside the call. With one, every route takes
/// it from the catalog preset the call names ([`resolve_caller_role`]), the same
/// preset the runner fetched its catalog with. Neither the scope's kind nor
/// the call's arguments ever decide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CallerRole {
    #[default]
    Head,
    Worker,
    Reader,
}

impl CallerRole {
    pub fn from_preset(preset: CatalogPreset) -> Self {
        match preset {
            CatalogPreset::Head => Self::Head,
            CatalogPreset::Worker => Self::Worker,
            CatalogPreset::Reader => Self::Reader,
        }
    }

    /// Whether the core treats the caller as a delegated worker.
    pub fn is_worker(self) -> bool {
        self == Self::Worker
    }

    /// Whether the tools this caller has include `bash_watch`. A worker
    /// preset includes it; a presetless legacy plugin worker has its own watch
    /// tool, while a presetless v1 call is resolved as `Head`.
    pub fn has_bash_watch(self) -> bool {
        self == Self::Worker
    }
}

/// What a tool call that names no catalog preset gets on a route without a
/// daemon scope stamp.
///
/// SUBC's rule is that a provider chooses this explicitly, and never the most
/// capable preset. Every caller today sends no preset on an unscoped route:
/// the OpenCode and Pi plugins, Broca's legacy tool routes, and `direct`
/// callers. `head` keeps every one of them on exactly the behaviour they had
/// before presets existed. A scoped route has no default at all (see
/// [`resolve_caller_role`]).
pub const UNSCOPED_DEFAULT_PRESET: CatalogPreset = CatalogPreset::Head;

/// The one place a tool call's preset becomes the role it runs under.
///
/// `preset` is the call's `ToolCallRequest.preset` (subc-protocol 0.29), the
/// same preset the runner fetched its catalog with. A known preset applies,
/// and an unknown one is refused by name. A call that names none is refused
/// on a route the daemon stamped with a scope, because a scoped session always
/// has a plan that names a preset. On an unscoped route it gets the AFT
/// plugins' `worker_session` role when the call carries that flag, and
/// [`UNSCOPED_DEFAULT_PRESET`] otherwise.
pub fn resolve_caller_role(
    preset: Option<&str>,
    scoped_route: bool,
    plugin_worker_flag: bool,
) -> Result<CallerRole, ErrorBody> {
    match preset {
        Some(name) => CatalogPreset::parse("preset", Some(name)).map(CallerRole::from_preset),
        None if scoped_route => Err(errors::invalid_request(
            "preset",
            "a tool call on a route bound under a scope must name its catalog preset (\"head\", \"worker\" or \"reader\")",
        )),
        None if plugin_worker_flag => Ok(CallerRole::Worker),
        None => Ok(CallerRole::from_preset(UNSCOPED_DEFAULT_PRESET)),
    }
}

/// The catalog tool a head's call reaches when it names the tool as a runner
/// head's catalog serves it: the plugins' name (`aft_zoom` for `zoom`, see
/// [`crate::tool_gate::canonical_tool_name`]). `None` for a catalog name, and
/// for any name no catalog tool is served under.
fn head_catalog_name(name: &str) -> Option<&'static str> {
    METADATA
        .iter()
        .map(|(bare, _, _)| *bare)
        .find(|bare| *bare != name && runner_tool_name(bare) == name)
}

/// Normalize a runner's tool name before admission, recording and dispatch.
/// Heads may use their plugin-style names; any preset may send the old patch
/// spelling from a pinned catalog. A matching schema pin is renamed with it.
pub fn route_head_call_name(
    call: &mut cortexkit_role_tool_provider::call::ToolCallRequest,
    scoped_route: bool,
) -> Option<String> {
    let catalog_name = if call.name == "apply_patch" {
        "patch"
    } else if matches!(
        resolve_caller_role(call.preset.as_deref(), scoped_route, false),
        Ok(CallerRole::Head)
    ) {
        head_catalog_name(&call.name)?
    } else {
        return None;
    };
    let renamed_pin = call
        .schema_pin
        .as_deref()
        .and_then(|pin| versions::rename_pin(pin, &call.name, catalog_name));
    call.name = catalog_name.into();
    renamed_pin.and_then(|pin| call.schema_pin.replace(pin))
}

/// The key a runner head's catalog records its edit mode under: the bind
/// identity, scope and preset key of the other per-preset catalog params (see
/// `remote_policy::session_preset_key`), with the `head` preset. A call from a
/// route with a run owner (a codemode program's call) is made with that
/// owner's catalog, so it uses the owner route's key. `None` for a route that
/// can hold no record: one that is not a v1 route, or has no scope or no
/// authenticated principal.
pub fn head_catalog_key(identity: &super::RouteIdentity) -> Option<crate::db::rich_ui::PresetKey> {
    let identity = identity
        .run_owner
        .as_ref()
        .map_or(identity, |owner| &owner.owner_route);
    if identity.role != RouteRole::ToolProviderV1 {
        return None;
    }
    super::remote_policy::session_preset_key(identity, CatalogPreset::Head.name())
}

/// Record the edit mode a runner head's catalog was rendered for under the
/// route's [`head_catalog_key`], and install the session's hashline binding to
/// match, so its `read` mints the tags its hashline `edit` addresses.
///
/// The head keeps this catalog across AFT restarts, route closes and rebinds,
/// so the record in aft.db, not this process, is what its later calls are
/// decoded by (see `run_tool_call::resolve_head_edit_mode`). A catalog that is
/// no longer hashline (a model without `edit`, a disabled `read`, a changed
/// setting) turns off the binding an earlier hashline catalog installed; a
/// binding that came from elsewhere is left as it is. An error means the
/// record could not be written, and the catalog must not be acknowledged.
pub(super) fn record_runner_head_edit_mode(
    ctx: &crate::context::AppContext,
    identity: &super::RouteIdentity,
    registration: RegistrationRequest,
) -> Result<(), ErrorBody> {
    let hashline = registration.effective();
    // Without a key or a database there is nothing to record, and
    // `remote_policy::catalog_inner` renders such a catalog without the
    // hashline arm, so it matches the standard grammar its calls get.
    let (Some(key), Some(db)) = (head_catalog_key(identity), ctx.db()) else {
        return Ok(());
    };
    let unavailable = || {
        ErrorBody::new(
            "database_unavailable",
            "catalog edit mode persistence unavailable",
        )
    };
    let prior = {
        let conn = db.lock().map_err(|_| unavailable())?;
        let prior =
            crate::db::catalog_edit_modes::lookup(&conn, &key).map_err(|_| unavailable())?;
        crate::db::catalog_edit_modes::record(
            &conn,
            &key,
            hashline,
            crate::bash_background::persistence::unix_millis() as i64,
        )
        .map_err(|_| unavailable())?;
        prior
    };
    // Registering can wait for the session's in-flight edits to finish, so it
    // runs after the database lock is released.
    if hashline || prior == Some(true) {
        ctx.hashline_bindings().register(
            crate::run_tool_call::hashline_binding_root(ctx, &identity.project_root),
            identity.session.clone(),
            registration,
        );
    }
    Ok(())
}

#[cfg(test)]
mod ledger_terminal_tests {
    use super::*;
    use crate::db::call_ledger::Key;
    use crate::subc::{control_flags, route_key, Frame, FrameType, PersistentCancelSignal};

    fn unregistered_withdraw_fixture(
        pid: Option<u32>,
        pgid: Option<i32>,
    ) -> (
        tempfile::TempDir,
        std::sync::Arc<crate::context::AppContext>,
        WithdrawKill,
    ) {
        use crate::db::call_ledger::{self as ledger, State};
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::subc::test_support::test_ctx();
        let db = std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let key = Key {
            carrier: "carrier".into(),
            call_key: "running".into(),
        };
        let task = "bash-0123456789abcdef";
        let conn = db.lock().unwrap();
        ledger::admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
        ledger::link_task(&conn, &key, task).unwrap();
        conn.execute(
            "INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,pid,pgid,metadata) VALUES('h','s',?1,'elsewhere','sleep','cwd','running',?2,?3,?4,'{}')",
            rusqlite::params![task, ledger::now_ms(), pid, pgid],
        )
        .unwrap();
        let ledger::Withdrawal::Answer {
            body,
            kill_task: Some(task),
            ..
        } = ledger::withdraw(&conn, &key, None, 100, usize::MAX).unwrap()
        else {
            panic!("a running linked call must name its task to kill");
        };
        assert!(!ctx.bash_background().holds_task(&task));
        (dir, ctx, WithdrawKill { key, task, body })
    }

    #[cfg(unix)]
    fn exited_withdraw_process_pid() -> u32 {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[cfg(unix)]
    #[test]
    fn withdraw_unregistered_gone_process_freezes_identical_answer() {
        use crate::db::call_ledger as ledger;
        let pid = exited_withdraw_process_pid();
        let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(pid), None);
        let db = ctx.db().unwrap();
        assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
        let conn = db.lock().unwrap();
        let row = ledger::get(&conn, &kill.key).unwrap().unwrap();
        assert_eq!(row.withdraw_answer.as_deref(), Some(kill.body.as_slice()));
        // Even a later conflicting process snapshot cannot change the frozen reply.
        conn.execute(
            "UPDATE bash_tasks SET pid=?1 WHERE task_id=?2",
            rusqlite::params![std::process::id(), kill.task],
        )
        .unwrap();
        let ledger::Withdrawal::Answer {
            body, kill_task, ..
        } = ledger::withdraw(&conn, &kill.key, None, 200, usize::MAX).unwrap()
        else {
            panic!("a retry must return the frozen answer");
        };
        assert_eq!(body, kill.body);
        assert!(kill_task.is_none());
    }

    #[cfg(target_os = "linux")]
    fn unregistered_scoped_withdraw_fixture(
        events: Option<&str>,
    ) -> (
        tempfile::TempDir,
        std::sync::Arc<crate::context::AppContext>,
        WithdrawKill,
        std::path::PathBuf,
    ) {
        let (dir, ctx, kill) =
            unregistered_withdraw_fixture(Some(exited_withdraw_process_pid()), None);
        let cgroup = dir
            .path()
            .join(format!("user@{}.service", unsafe { libc::geteuid() }))
            .join("aft.slice")
            .join(format!("aft-task-{}.scope", kill.task));
        if let Some(events) = events {
            std::fs::create_dir_all(&cgroup).unwrap();
            std::fs::write(cgroup.join("cgroup.events"), events).unwrap();
        }
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let row = crate::db::bash_tasks::bash_task_by_id(&conn, &kill.task)
            .unwrap()
            .unwrap();
        let mut metadata = crate::bash_background::persistence::PersistedTask::from(row);
        *metadata.memory_policy_mut() = serde_json::from_value(json!({
            "mib": 64,
            "kind": "Linux task scope memory.max",
            "cgroup": cgroup,
        }))
        .unwrap();
        conn.execute(
            "UPDATE bash_tasks SET metadata=?1 WHERE task_id=?2",
            rusqlite::params![serde_json::to_string(&metadata).unwrap(), kill.task],
        )
        .unwrap();
        (dir, ctx, kill, cgroup)
    }

    /// An unconfirmed withdrawal is refused with exactly the published
    /// `withdraw-pending.json` sample that carries no delay hint, which the
    /// role classes as retryable.
    fn assert_withdraw_pending(refused: &ErrorBody) {
        let (_, samples) = cortexkit_role_tool_provider::vectors::FILES
            .iter()
            .find(|(file, _)| *file == "withdraw-pending.json")
            .expect("the role ships its withdraw-pending samples");
        let samples: Value = serde_json::from_str(samples).unwrap();
        let unhinted = samples["samples"]
            .as_array()
            .unwrap()
            .iter()
            .find(|sample| sample["error"].get("detail").is_none())
            .expect("a sample without a delay hint");
        assert_eq!(
            serde_json::to_vec(refused).unwrap(),
            serde_json::to_vec(&unhinted["error"]).unwrap()
        );
        assert!(errors::is_transient(&refused.code));
    }

    #[cfg(target_os = "linux")]
    fn assert_scoped_withdraw_pending(ctx: &crate::context::AppContext, kill: &WithdrawKill) {
        use crate::db::call_ledger as ledger;
        let refused = kill_withdrawn_call(ctx, kill).unwrap_err();
        assert_withdraw_pending(&refused);
        let db = ctx.db().unwrap();
        assert!(ledger::get(&db.lock().unwrap(), &kill.key)
            .unwrap()
            .unwrap()
            .withdraw_answer
            .is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdraw_unregistered_recorded_scope_empty_or_absent_freezes_answer() {
        use crate::db::call_ledger as ledger;
        for events in [None, Some("populated 0\n")] {
            let (_dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(events);
            assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            let ledger::Withdrawal::Answer {
                body, kill_task, ..
            } = ledger::withdraw(&conn, &kill.key, None, 200, usize::MAX).unwrap()
            else {
                panic!("a retry must return the frozen answer");
            };
            assert_eq!(body, kill.body);
            assert!(kill_task.is_none());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdraw_unregistered_recorded_scope_populated_keeps_answer_unfrozen() {
        let (_dir, ctx, kill, _cgroup) =
            unregistered_scoped_withdraw_fixture(Some("populated 1\n"));
        assert_scoped_withdraw_pending(&ctx, &kill);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdraw_unregistered_recorded_runtime_scope_keeps_descendants_unfrozen() {
        let (dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(Some("populated 1\n"));
        let db = ctx.db().unwrap();
        {
            let conn = db.lock().unwrap();
            let row = crate::db::bash_tasks::bash_task_by_id(&conn, &kill.task)
                .unwrap()
                .unwrap();
            let mut metadata = crate::bash_background::persistence::PersistedTask::from(row);
            *metadata.memory_policy_mut() = None;
            *metadata.task_scope_runtime_ms_mut() = Some(60_000);
            conn.execute(
                "UPDATE bash_tasks SET metadata=?1 WHERE task_id=?2",
                rusqlite::params![serde_json::to_string(&metadata).unwrap(), kill.task],
            )
            .unwrap();
        }
        let current = dir.path().join(format!(
            "user@{}.service/app.slice/module.service",
            unsafe { libc::geteuid() }
        ));
        aft_engine::test_bridge::bash_remote::task_scope::with_local_recovery_mount_for_test(
            current,
            dir.path().to_path_buf(),
            || {
                assert_scoped_withdraw_pending(&ctx, &kill);
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdraw_unregistered_recorded_scope_lookup_error_keeps_answer_unfrozen() {
        let (_dir, ctx, kill, cgroup) = unregistered_scoped_withdraw_fixture(Some("populated 0\n"));
        std::fs::remove_dir_all(&cgroup).unwrap();
        // A self-referencing link makes try_exists fail, rather than report absence.
        std::os::unix::fs::symlink(cgroup.file_name().unwrap(), &cgroup).unwrap();
        assert!(cgroup.try_exists().is_err());
        assert_scoped_withdraw_pending(&ctx, &kill);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdraw_unregistered_recorded_scope_unconfirmed_population_keeps_answer_unfrozen() {
        let (_dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(Some(""));
        assert_scoped_withdraw_pending(&ctx, &kill);
    }

    #[test]
    fn withdraw_unregistered_live_process_keeps_answer_unfrozen() {
        use crate::db::call_ledger as ledger;
        let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(std::process::id()), None);
        let refused = kill_withdrawn_call(&ctx, &kill).unwrap_err();
        assert_withdraw_pending(&refused);
        assert!(crate::bash_background::process::is_process_alive(
            std::process::id()
        ));
        let db = ctx.db().unwrap();
        assert!(ledger::get(&db.lock().unwrap(), &kill.key)
            .unwrap()
            .unwrap()
            .withdraw_answer
            .is_none());
    }

    #[test]
    fn withdraw_unregistered_unknown_identity_keeps_answer_unfrozen() {
        use crate::db::call_ledger as ledger;
        let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(0), None);
        let refused = kill_withdrawn_call(&ctx, &kill).unwrap_err();
        assert_withdraw_pending(&refused);
        let db = ctx.db().unwrap();
        assert!(ledger::get(&db.lock().unwrap(), &kill.key)
            .unwrap()
            .unwrap()
            .withdraw_answer
            .is_none());
    }

    /// A withdraw whose running call could not be stopped stores no answer
    /// and is refused as retryable, so a retry tries again. Once the task's
    /// record shows it stopped, the answer is stored and returned.
    #[test]
    fn withdraw_without_a_landed_kill_stores_no_answer_and_is_retryable() {
        use crate::db::call_ledger::{self as ledger, State};
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::subc::test_support::test_ctx();
        let db = std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let key = Key {
            carrier: "carrier".into(),
            call_key: "running".into(),
        };
        let task = "bash-0123456789abcdef";
        {
            let conn = db.lock().unwrap();
            ledger::admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
            ledger::link_task(&conn, &key, task).unwrap();
            conn.execute(
                "INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,metadata) VALUES('h','s',?1,'elsewhere','sleep','cwd','running',1,'{}')",
                [task],
            )
            .unwrap();
        }
        let Ok(ledger::Withdrawal::Answer {
            body,
            kill_task: Some(kill_task),
            ..
        }) = ledger::withdraw(&db.lock().unwrap(), &key, None, 100, usize::MAX)
        else {
            panic!("a running linked call must name its task to kill");
        };
        let kill = WithdrawKill {
            key: key.clone(),
            task: kill_task,
            body,
        };
        assert!(!ctx.bash_background().holds_task(task));
        let refused = kill_withdrawn_call(&ctx, &kill).expect_err("no registry holds the task");
        assert_withdraw_pending(&refused);
        let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
        assert!(
            row.withdraw_answer.is_none(),
            "an unstopped call has no stored answer"
        );

        db.lock()
            .unwrap()
            .execute(
                "UPDATE bash_tasks SET status='killed' WHERE task_id=?1",
                [task],
            )
            .unwrap();
        assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
        let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
        assert_eq!(row.withdraw_answer.as_deref(), Some(kill.body.as_slice()));
    }

    #[tokio::test]
    async fn daemon_edge_permission_hold_keeps_plan_arguments_owned() {
        use crate::db::call_ledger::{self as ledger, State};
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("held-copy-work");
        let ctx = test_support::test_ctx();
        ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&_dir.path().join("aft.db")).unwrap(),
        )));
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut identity = test_support::route_identity(&root, "session");
        let inner = std::sync::Arc::get_mut(&mut identity.0).unwrap();
        inner.role = RouteRole::ToolProviderV1;
        inner.trust = BindTrust::Untrusted;
        inner.consumer_elicitation_capable = true;
        let key = LedgerEdge::key(&identity, "held-copy-key");
        let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
        let arguments =
            json!({"command":"printf hello","description":"Print the requested greeting"});
        let body = json!({"name":"bash", "arguments":arguments, "call_key":"held-copy-key"});
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                7,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(std::time::Instant::now()),
        };
        let (edge, mut ready) = LedgerEdge::new();
        let (writer, _receiver) = tokio::sync::mpsc::channel(10);
        KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
        assert!(edge
            .defer(
                decoded,
                &routes,
                &executor,
                &writer,
                &std::sync::Arc::new(DispatchPathMetrics::new())
            )
            .is_ok());
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.body().unwrap()["arguments"], arguments);
        let copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
        assert_eq!(copies[1], serde_json::to_vec(&arguments).unwrap().len());
        assert_eq!(copies[2], 0);
        let db = ctx.db().unwrap();
        assert_eq!(
            ledger::get(&db.lock().unwrap(), &key)
                .unwrap()
                .unwrap()
                .state,
            State::Prepared
        );
    }

    #[tokio::test]
    async fn daemon_edge_keyed_calls_bound_argument_and_terminal_copies() {
        use crate::db::call_ledger::{self as ledger, State};
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("keyed-copy-work");
        let ctx = test_support::test_ctx();
        let path = _dir.path().join("aft.db");
        ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&path).unwrap(),
        )));
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut identity = test_support::route_identity(&root, "session");
        std::sync::Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
        let key = LedgerEdge::key(&identity, "copy-key");
        let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
        let (edge, mut ready) = LedgerEdge::new();
        let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
        let (actual, mut receiver) = tokio::sync::mpsc::channel(10);
        let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
        let body = json!({"name":"read", "arguments":{"filePath":"r".repeat(32768)}, "call_key":"copy-key"});
        let decode = |body: &Value, corr| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                corr,
                serde_json::to_vec(body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(std::time::Instant::now()),
        };
        KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
        assert!(edge
            .defer(decode(&body, 7), &routes, &executor, &writer, &metrics)
            .is_ok());
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.frame.header.corr, 7);
        let payload = serde_json::to_vec(&json!({"text":"result".repeat(32768)})).unwrap();
        let frame = Frame::build(
            FrameType::Response,
            control_flags(),
            42,
            1,
            7,
            payload.clone(),
        )
        .unwrap();
        send_reliable_writer_frame(&writer, &metrics, frame, "copy work test")
            .await
            .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.body(), payload);
        // After the proxy forwards the response, a separate SQLite connection
        // must see its committed ledger result. Merely scheduling that write
        // could lose an already visible result if the process crashes first.
        let conn = crate::db::open(&path).unwrap();
        let row = ledger::get(&conn, &key).unwrap().unwrap();
        assert_eq!(row.state, State::Settled);
        use sha2::Digest;
        let canonical = format!(
            r#"{{"arguments":{{"filePath":"{}"}},"name":"read","schema_pin":null}}"#,
            "r".repeat(32768)
        );
        let digest = format!("{:x}", sha2::Sha256::digest(canonical.as_bytes()));
        assert_eq!(row.digest, digest);
        assert_eq!(row.frame.unwrap().body, payload);
        let first = KEYED_COPY_BYTES.with(std::cell::Cell::get);
        eprintln!(
            "keyed first copy_bytes={first:?} response_bytes={}",
            payload.len()
        );
        let mut repeat_copies = Vec::new();
        for (label, corr, request_body) in [
            ("replay", 8, body.clone()),
            (
                "conflict",
                9,
                json!({"name":"read", "arguments":{"filePath":"different"}, "call_key":"copy-key"}),
            ),
        ] {
            KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
            assert!(edge
                .defer(
                    decode(&request_body, corr),
                    &routes,
                    &executor,
                    &writer,
                    &metrics
                )
                .is_ok());
            let replay = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(replay.header.corr, corr);
            assert!(ready.try_recv().is_err());
            let copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
            eprintln!("keyed {label} copy_bytes={copies:?}");
            repeat_copies.push((
                label,
                copies,
                serde_json::to_vec(&request_body).unwrap().len(),
            ));
        }
        KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
        let keyless_body = json!({"name":"read", "arguments":{"filePath":"r".repeat(32768)}});
        assert!(edge
            .defer(
                decode(&keyless_body, 10),
                &routes,
                &executor,
                &writer,
                &metrics
            )
            .is_err());
        let keyless = KEYED_COPY_BYTES.with(std::cell::Cell::get);
        eprintln!("keyless copy_bytes={keyless:?}");
        KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
        let write = json!({"name":"write", "arguments":{"filePath":"file.rs", "content":"x".repeat(32768)}, "call_key":"write-copy-key"});
        assert!(edge
            .defer(decode(&write, 11), &routes, &executor, &writer, &metrics)
            .is_ok());
        tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        send_reliable_writer_frame(
            &writer,
            &metrics,
            Frame::build(
                FrameType::Response,
                control_flags(),
                42,
                1,
                11,
                payload.clone(),
            )
            .unwrap(),
            "write copy test",
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let write_copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
        eprintln!("keyed write copy_bytes={write_copies:?}");
        assert_eq!(
            first,
            [serde_json::to_vec(&body).unwrap().len(), 0, payload.len()]
        );
        assert_eq!(
            write_copies,
            [serde_json::to_vec(&write).unwrap().len(), 0, payload.len()]
        );
        assert_eq!(
            keyless,
            [serde_json::to_vec(&keyless_body).unwrap().len(), 0, 0],
            "keyless"
        );
        for (label, copies, envelope_bytes) in repeat_copies {
            assert_eq!(copies, [envelope_bytes, 0, 0], "{label}");
        }
        proxy.abort();
    }

    fn request() -> Frame {
        Frame::build(FrameType::Request, control_flags(), 42, 1, 7, Vec::new()).unwrap()
    }

    fn key() -> Key {
        Key {
            carrier: "first-party".into(),
            call_key: "repeat".into(),
        }
    }

    fn yield_admission_request(corr: u64, body: Value) -> crate::subc::DecodedFrame {
        crate::subc::DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: crate::run_tool_call::PhaseTrace::new(Instant::now()),
        }
    }

    #[tokio::test]
    async fn runner_restart_yield_waits_for_call_ledger_admission() {
        crate::subc::lower_hooks::register();
        use crate::subc::*;
        let (dir, root) = test_support::test_root("yield-during-admission");
        let ctx = test_support::test_ctx();
        ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked = executor.submit_async(
            root.clone(),
            crate::executor::Lane::CallLedger,
            "block-yield-admission".into(),
            Box::new(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                crate::protocol::Response::success("block-yield-admission", json!({}))
            }),
        );
        started_rx.await.unwrap();
        let mut identity = test_support::route_identity_with_harness(
            &root,
            "session",
            BindTrust::FirstParty,
            "runner",
        );
        let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
        data.role = RouteRole::ToolProviderV1;
        data.call_yield = true;
        data.held_reply = true;
        data.tool_result_body = true;
        let route = route_key(42, 1);
        let key = LedgerEdge::key(&identity, "admission-watch");
        let routes = std::collections::HashMap::from([(route, identity)]);
        // This test holds admission on purpose. On a loaded CI runner more than
        // the production one-second wait can pass between the yield and the
        // checks below, and the yield would then be answered by design.
        let (edge, mut ready) = LedgerEdge::new_with_yield_admission_wait(Duration::from_secs(30));
        let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
        let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
        let signal = metrics.watch_yields.register(route, 7, None);
        crate::tools_test_support::install_watch_wait_fixture(
            &signal,
            crate::subc::call_yield::WatchWait::new(
                ctx.clone(),
                crate::protocol::RawRequest {
                    id: "7".into(),
                    command: "bash_watch".into(),
                    session_id: Some("session".into()),
                    params: json!({"task_id":"pending-watch", "timeout_ms":10000}),
                    lsp_hints: None,
                },
                crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                10000,
            ),
        );
        let watch = yield_admission_request(
            7,
            json!({"name":"bash_watch", "preset":"worker", "call_key":key.call_key, "arguments":{"taskId":"pending-watch", "timeoutMs":10000}}),
        );
        edge.note_received(&watch, &routes);
        assert!(edge.calls.lock().unwrap().is_empty());
        assert!(ready.try_recv().is_err());
        let sent = Instant::now();
        assert!(edge.defer(
            yield_admission_request(8, json!({"name":"tool.yield", "arguments":{"call_key":key.call_key, "reason":"runner_restart"}})),
            &routes, &executor, &writer, &metrics,
        ).is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.recv())
                .await
                .is_err(),
            "a received call must not answer unknown_call while its admission is blocked"
        );
        assert!(edge
            .defer(watch, &routes, &executor, &writer, &metrics)
            .is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.recv())
                .await
                .is_err(),
            "the same yield must stay pending across policy and ledger admission waits"
        );
        release_tx.send(()).unwrap();
        blocked.await.unwrap();
        let admitted = tokio::time::timeout(Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.frame.header.corr, 7);
        let mut held = false;
        let mut accepted = false;
        for _ in 0..2 {
            let frame = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            match frame.header.corr {
                7 => {
                    assert_eq!(body["held"], json!({"reason":"running", "yielded":true}));
                    held = true;
                }
                8 => {
                    assert_eq!(body, json!({"answer":"accepted"}));
                    accepted = true;
                }
                other => panic!("unexpected response corr={other}: {body}"),
            }
        }
        assert!(held && accepted);
        assert!(sent.elapsed() < Duration::from_secs(5));
        assert_eq!(
            crate::db::call_ledger::get(&ctx.db().unwrap().lock().unwrap(), &key)
                .unwrap()
                .unwrap()
                .state,
            crate::db::call_ledger::State::DispatchStarted
        );
        assert!(crate::subc::call_yield::watch_finished(
            &signal,
            &crate::protocol::Response::success(
                "7",
                json!({"task_id":"pending-watch", "output":"watch completed", "status":"completed"})
            )
        ));
        assert_eq!(
            crate::db::call_ledger::get(&ctx.db().unwrap().lock().unwrap(), &key)
                .unwrap()
                .unwrap()
                .state,
            crate::db::call_ledger::State::Settled
        );
    }

    #[tokio::test]
    async fn runner_restart_yield_bounds_admission_wait_and_handles_completion_before_reply() {
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("yield-admission-bounds");
        for completed in [false, true] {
            let mut identity = test_support::route_identity(&root, "session");
            let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            data.call_yield = true;
            let key = LedgerEdge::key(&identity, "pending-watch");
            let (edge, _) = LedgerEdge::new();
            let request = yield_admission_request(
                7,
                json!({"name":"bash_watch", "call_key":key.call_key, "arguments":{"taskId":"pending-watch"}}),
            );
            edge.note_received(
                &request,
                &std::collections::HashMap::from([(route_key(42, 1), identity.clone())]),
            );
            assert!(edge.held_since().is_empty());
            assert!(edge.drain_for_module_drain().unwrap().is_empty());
            let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
            let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
            let body = json!({"name":"tool.yield", "arguments":{"call_key":key.call_key, "reason":"runner_restart"}});
            let executor = std::sync::Arc::new(crate::context::Executor::new());
            let sent = Instant::now();
            edge.call_yield(
                yield_admission_request(8, body.clone()),
                &body,
                &identity,
                &executor,
                &writer,
                &metrics,
            );
            if completed {
                // Admission and completion can both happen before the waiter
                // first polls. Its subscription must retain that notification.
                let pending = edge
                    .received
                    .lock()
                    .unwrap()
                    .remove(&(route_key(42, 1), 7))
                    .unwrap();
                pending.live.send_replace(true);
            }
            let frame = tokio::time::timeout(Duration::from_secs(30), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.body).unwrap(),
                json!({"answer":"not_yieldable", "reason":"not_waiting"}),
                "completed={completed}"
            );
            assert!(sent.elapsed() < Duration::from_secs(3));
            if !completed {
                let pending = edge.admission_for_yield(route_key(42, 1), &key).unwrap();
                assert!(edge.unrouted_shells(&Default::default()).is_empty());
                assert!(edge.received.lock().unwrap().is_empty());
                assert!(
                    pending.has_changed().is_err(),
                    "retired routes must drop their observation senders"
                );
            }
            let unknown = json!({"name":"tool.yield", "arguments":{"call_key":"never-received", "reason":"runner_restart"}});
            edge.call_yield(
                yield_admission_request(9, unknown.clone()),
                &unknown,
                &identity,
                &executor,
                &writer,
                &metrics,
            );
            let frame = tokio::time::timeout(Duration::from_secs(30), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.body).unwrap(),
                json!({"answer":"unknown_call"})
            );
        }
    }

    #[tokio::test]
    async fn drained_ledger_admission_never_dispatches_and_settles_not_started() {
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("drained-ledger-admission");
        let ctx = test_support::test_ctx();
        ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
            crate::db::open(&_dir.path().join("aft.db")).unwrap(),
        )));
        assert!(ctx.db().is_some());
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held = executor.submit_async(
            root.clone(),
            crate::executor::Lane::CallLedger,
            "held-admission-lane".into(),
            Box::new(move |_| {
                started_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                crate::protocol::Response::success("held-admission-lane", json!({}))
            }),
        );
        started_rx.await.unwrap();
        let mut identity = test_support::route_identity(&root, "session");
        std::sync::Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
        let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
        let (edge, mut ready) = LedgerEdge::new();
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None, launch_restore: None, codemode_policies: None,
            frame: Frame::build(FrameType::Request, control_flags(), 42, 1, 7, serde_json::to_vec(&json!({"name":"read", "arguments":{"filePath":"README.md"}, "call_key":"drain-key"})).unwrap()).unwrap(),
            phase_trace: PhaseTrace::new(std::time::Instant::now()),
        };
        let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
        assert!(edge
            .defer(
                decoded,
                &routes,
                &executor,
                &writer,
                &std::sync::Arc::new(DispatchPathMetrics::new())
            )
            .is_ok());
        assert_eq!(edge.drain_for_module_drain().unwrap().len(), 1);
        release_tx.send(()).unwrap();
        held.await.unwrap();
        let key = LedgerEdge::key(routes.get(&route_key(42, 1)).unwrap(), "drain-key");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let row = {
                    let db = ctx.db().unwrap();
                    let conn = db.lock().unwrap();
                    crate::db::call_ledger::get(&conn, &key).unwrap()
                };
                if row.is_some_and(|row| {
                    row.state == crate::db::call_ledger::State::Settled
                        && row.outcome.as_deref() == Some("not_started")
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(ready.try_recv().is_err());
        assert!(receiver.try_recv().is_err());
        assert!(edge.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn keyed_admission_sweeps_are_coalesced_per_root_and_keep_targeted_expiry() {
        let (_dir, root) = crate::subc::test_support::test_root("sweep-rate");
        let (edge, _) = LedgerEdge::new();
        let now = std::time::Instant::now();
        assert!(edge.sweep_due(&root, now));
        assert!(!edge.sweep_due(&root, now));
        assert!(edge.sweep_due(&root, now + crate::subc::DRAIN_TICK_PERIOD));
        let admission = include_str!("tool_provider/ledger_admission.rs");
        let targeted_expiry = admission.find("ledger::reduce_expired").unwrap();
        let decide = admission.find("ledger::admit_or_probe").unwrap();
        assert!(targeted_expiry < decide);
    }

    #[test]
    fn module_drain_counts_and_claims_ledger_admission_terminal_once() {
        let (edge, _) = LedgerEdge::new();
        let cancel = PersistentCancelSignal::new();
        let terminal_claim = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        edge.waiting.lock().unwrap().insert(
            (route_key(42, 1), 7),
            LedgerWait {
                admission: crate::subc::AdmissionWait::from_decoded(
                    &crate::subc::DecodedFrame {
                        parsed_body: Default::default(),
                        confinement: None,
                        launch_restore: None,
                        codemode_policies: None,
                        frame: request(),
                        phase_trace: crate::run_tool_call::PhaseTrace::new(
                            std::time::Instant::now(),
                        ),
                    },
                    "read",
                ),
                cancel: cancel.clone(),
                terminal_claim: terminal_claim.clone(),
                undispatched: None,
                attached_repeat: false,
                stop_report: None,
            },
        );
        let census = crate::subc::drain::held_request_census(
            &std::sync::Arc::default(),
            &crate::subc::PendingSubcResponses::default(),
            &crate::subc::DispatchPathMetrics::new(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            0,
            &crate::subc::persistence::DatabaseWaits::default(),
            &edge,
        );
        assert_eq!(census.total(), 1);
        let frames = edge.drain_for_module_drain().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].header.corr, 7);
        assert!(cancel.is_cancelled());
        assert!(terminal_claim.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!edge.has_waiting(&request()));
        assert!(edge.drain_for_module_drain().unwrap().is_empty());
    }

    #[test]
    fn missing_recorded_terminal_retires_attachment_with_unknown_retention() {
        let (edge, _) = LedgerEdge::new();
        edge.waiting.lock().unwrap().insert(
            (route_key(42, 1), 7),
            LedgerWait {
                admission: crate::subc::AdmissionWait::from_decoded(
                    &crate::subc::DecodedFrame {
                        parsed_body: Default::default(),
                        confinement: None,
                        launch_restore: None,
                        codemode_policies: None,
                        frame: request(),
                        phase_trace: crate::run_tool_call::PhaseTrace::new(
                            std::time::Instant::now(),
                        ),
                    },
                    "read",
                ),
                cancel: PersistentCancelSignal::new(),
                terminal_claim: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                undispatched: None,
                attached_repeat: false,
                stop_report: None,
            },
        );
        let frame = edge
            .finish_recorded_result(&request(), &key(), None)
            .unwrap();
        assert!(edge.waiting.lock().unwrap().is_empty());
        assert_eq!(frame.header.corr, 7);
        assert_eq!(frame.header.ty, FrameType::Error);
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["code"], "result_not_retained");
        assert_eq!(body["detail"]["outcome"], "unknown");
    }

    #[test]
    fn ledger_admission_refusal_uses_the_called_tools_formatter() {
        let call =
            serde_json::from_value(serde_json::json!({"name":"search","arguments":{}})).unwrap();
        let result = ledger_refusal_result(
            &call,
            crate::protocol::Response::error("call", "database_unavailable", "ledger offline"),
            std::path::Path::new("."),
        );
        assert_eq!(
            result.text,
            "semantic_search: database_unavailable — ledger offline"
        );
    }

    #[cfg(test)]
    #[cfg(not(windows))]
    use aft_engine::test_bridge::bash_remote::PersistedTaskTestExt as _;
}

#[cfg(test)]
mod settlement_failure_tests {
    use super::*;
    use crate::subc::*;

    async fn failed_settlement(case: &str, body: Vec<u8>) -> Frame {
        let original = Frame::build(FrameType::Response, control_flags(), 42, 3, 7, body).unwrap();
        failed_settlement_frame(case, original.into()).await
    }

    async fn failed_settlement_frame(case: &str, original: WriterFrame) -> Frame {
        let (_dir, root) = test_support::test_root("ledger-settlement-failure");
        let executor = Arc::new(Executor::new());
        let key = crate::db::call_ledger::Key {
            carrier: "fixture".into(),
            call_key: "uncertain".into(),
        };
        if case != "missing-actor" {
            let ctx = test_support::test_ctx();
            if case != "missing-db" {
                let db = Arc::new(std::sync::Mutex::new(
                    crate::db::open(&_dir.path().join("aft.db")).unwrap(),
                ));
                {
                    let conn = db.lock().unwrap();
                    if case != "absent-row" {
                        crate::db::call_ledger::admit(
                            &conn,
                            &key,
                            "digest",
                            None,
                            crate::db::call_ledger::State::DispatchStarted,
                        )
                        .unwrap();
                    }
                    if case == "already-retained" {
                        crate::db::call_ledger::settle(
                            &conn,
                            &key,
                            &crate::db::call_ledger::RecordedFrame {
                                ty: FrameType::Response,
                                body: original.frame.body.clone(),
                            },
                            "ok",
                            None,
                            crate::db::call_ledger::now_ms(),
                        )
                        .unwrap();
                    }
                    if case == "sql" {
                        conn.execute_batch("CREATE TRIGGER refuse_settlement BEFORE UPDATE ON call_ledger BEGIN SELECT RAISE(ABORT, 'settlement fixture failure'); END;").unwrap();
                    }
                }
                if case == "poisoned-db" {
                    let poison = db.clone();
                    let _ = std::thread::spawn(move || {
                        let _guard = poison.lock().unwrap();
                        panic!("poison settlement fixture");
                    })
                    .join();
                }
                ctx.set_db(db);
            }
            executor.register_actor(root.clone(), ctx);
        }
        let (edge, _) = LedgerEdge::new();
        let route = route_key(42, 3);
        edge.calls.lock().unwrap().insert(
            (route, 7),
            LedgerCall {
                root,
                key,
                shell: false,
                detached: false,
                detach_ready: None,
                withdrawn: None,
                yieldable: None,
                yielded: false,
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (actual, mut receiver) = tokio::sync::mpsc::channel(4);
        let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
        send_reliable_writer_frame(&writer, &metrics, original, "settlement fixture")
            .await
            .unwrap();
        drop(writer);
        proxy.await.unwrap();
        let terminal = tokio::time::timeout(Duration::from_secs(30), receiver.recv())
            .await
            .unwrap()
            .expect("failed settlement must still answer the original caller");
        assert_eq!(
            terminal.header.ty,
            if case == "already-retained" {
                FrameType::Response
            } else {
                FrameType::Error
            },
            "{case}"
        );
        assert_eq!(
            (
                terminal.header.channel,
                terminal.header.epoch,
                terminal.header.corr
            ),
            (42, 3, 7)
        );
        assert_eq!(terminal.header.flags, control_flags());
        assert_eq!(metrics.writer_queued.load(Ordering::Relaxed), 1);
        decrement_counted_channel(&metrics.writer_queued);
        assert_eq!(metrics.writer_queued.load(Ordering::Relaxed), 0);
        assert!(
            tokio::time::timeout(Duration::from_secs(30), receiver.recv())
                .await
                .unwrap()
                .is_none(),
            "one original request has one terminal"
        );
        terminal.frame
    }

    async fn check_failure(case: &str) {
        let body = serde_json::to_vec(&serde_json::json!({"isError":false,"content":[{"type":"text","text":"already produced"}]})).unwrap();
        let terminal = failed_settlement(case, body.clone()).await;
        let error: Value = serde_json::from_slice(&terminal.body).unwrap();
        assert_eq!(error["code"], "outcome_unknown");
        assert!(error["message"]
            .as_str()
            .unwrap()
            .contains("replay is not guaranteed"));
        assert_eq!(
            error["detail"]["original_result_excerpt"],
            String::from_utf8(body).unwrap()
        );
        assert_eq!(error["detail"]["original_result_truncated"], false);
    }

    #[tokio::test]
    async fn missing_actor_settlement_answers_once_with_uncertain_durable_outcome() {
        check_failure("missing-actor").await;
    }
    #[tokio::test]
    async fn sql_settlement_failure_answers_once_with_uncertain_durable_outcome() {
        check_failure("sql").await;
    }
    #[tokio::test]
    async fn missing_database_settlement_does_not_claim_replayable_success() {
        check_failure("missing-db").await;
    }
    #[tokio::test]
    async fn poisoned_database_settlement_does_not_claim_replayable_success() {
        check_failure("poisoned-db").await;
    }

    #[tokio::test]
    async fn absent_ledger_row_does_not_claim_successful_settlement() {
        check_failure("absent-row").await;
    }

    #[tokio::test]
    async fn already_retained_matching_terminal_is_forwarded_without_uncertainty() {
        let body = serde_json::to_vec(&serde_json::json!({"isError":false,"content":[{"type":"text","text":"already produced"}]})).unwrap();
        let terminal = failed_settlement("already-retained", body.clone()).await;
        assert_eq!(terminal.body, body);
    }

    #[tokio::test]
    async fn uncertain_settlement_result_detail_is_bounded_and_disclosed() {
        let body = serde_json::to_vec(&serde_json::json!({"isError":false,"content":[{"type":"text","text":"é".repeat(16384)}]})).unwrap();
        let terminal = failed_settlement("sql", body).await;
        let error: Value = serde_json::from_slice(&terminal.body).unwrap();
        let excerpt = error["detail"]["original_result_excerpt"].as_str().unwrap();
        assert!(excerpt.len() <= 8192);
        assert_eq!(error["detail"]["original_result_truncated"], true);
    }

    #[tokio::test]
    async fn runner_settlement_failure_excerpt_is_model_only_and_plugin_excerpt_is_unchanged() {
        use subc_protocol::call_mode::CallMode;
        let (_dir, root) = test_support::test_root("runner-settlement-excerpt");
        let result = ToolCallResult {
            text: "Edited fixture.rs".into(),
            response: Response::success(
                "edit-id",
                json!({
                    "metadata":{"diff":"--- a/fixture.rs\n+++ b/fixture.rs\n-old private line\n+new private line\n"},
                    "output":"internal output", "output_preview":"internal output",
                }),
            ),
        };
        for (principal, mode, model_only) in [
            ("reserved:broca", CallMode::Classic, true),
            ("reserved:thalamus-harness", CallMode::Classic, true),
            ("direct", CallMode::Classic, false),
            ("reserved:broca", CallMode::Codemode, false),
            ("reserved:broca", CallMode::Flow, false),
            (
                "reserved:broca",
                CallMode::Unknown("future-mode".into()),
                false,
            ),
        ] {
            for tool_result_body in [false, true] {
                let mut identity = test_support::route_identity(&root, "settlement-excerpt");
                let data = Arc::get_mut(&mut identity.0).unwrap();
                data.tool_result_body = tool_result_body;
                data.call_mode = mode.clone();
                let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                    &mut data.spawn_principal
                else {
                    unreachable!("fixture route bind")
                };
                *principal_id = Some(principal.into());
                let outgoing = build_tool_response_frame(
                    PROTOCOL_VERSION,
                    route_key(42, 3),
                    7,
                    control_flags(),
                    &result,
                    &identity,
                )
                .unwrap();
                let original = outgoing.frame.body.clone();
                let terminal = failed_settlement_frame("sql", outgoing).await;
                let error: Value = serde_json::from_slice(&terminal.body).unwrap();
                assert_eq!(error["code"], "outcome_unknown");
                assert_eq!(error["message"], "The request produced a terminal result, but AFT could not confirm that it was durably recorded. Its durable outcome is uncertain; replay is not guaranteed.");
                assert_eq!(error["detail"]["original_result_truncated"], false);
                let excerpt = error["detail"]["original_result_excerpt"].as_str().unwrap();
                if model_only {
                    assert_eq!(
                        excerpt,
                        r#"{"content":[{"type":"text","text":"Edited fixture.rs"}],"isError":false}"#
                    );
                    assert!(
                        !excerpt.contains("private line") && !excerpt.contains("internal output")
                    );
                } else {
                    assert_eq!(excerpt.as_bytes(), original);
                    assert!(
                        excerpt.contains("private line") && excerpt.contains("internal output")
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod authorization_failure_tests {
    use super::*;
    use crate::subc::*;

    fn pending_ask(root: &ProjectRootId) -> PendingBashAsk {
        let identity =
            test_support::route_identity_with_trust(root, "authorization", BindTrust::Untrusted);
        PendingBashAsk {
            handles_progress: false,
            route: route_key(42, 3),
            tool_corr: 78,
            tool_flags: control_flags(),
            tool_ver: PROTOCOL_VERSION,
            root: root.clone(),
            project_root: root.as_path().to_path_buf(),
            session_id: identity.session.clone(),
            spawn_principal: identity.spawn_principal.clone(),
            edit_slot_survives: None,
            call_key: Some("authorization".into()),
            request_id: "authorization".into(),
            arguments: json!({"command":"printf must-not-run"}),
            format_context: crate::subc_format::FormatContext::default(),
            cancel: bash::BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            grants: Vec::new(),
            repeat: None,
            worker_session: false,
            worker_preset: false,
            reply_budget: crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
            asked_at: Instant::now(),
            expires_at: Instant::now() + Duration::from_secs(60),
        }
    }

    async fn authorization_failure(case: &str) {
        let (_dir, root) = test_support::test_root("authorization-failure");
        let executor = Arc::new(Executor::new());
        let ctx = test_support::test_ctx();
        let key = crate::db::call_ledger::Key {
            carrier: "fixture".into(),
            call_key: "authorization".into(),
        };
        if case != "missing-db" {
            let db = Arc::new(std::sync::Mutex::new(
                crate::db::open(&_dir.path().join("aft.db")).unwrap(),
            ));
            {
                let conn = db.lock().unwrap();
                crate::db::call_ledger::admit(
                    &conn,
                    &key,
                    "digest",
                    None,
                    crate::db::call_ledger::State::Prepared,
                )
                .unwrap();
                let state = if case == "first-transition" {
                    "Authorized"
                } else {
                    "DispatchStarted"
                };
                conn.execute_batch(&format!("CREATE TRIGGER refuse_authorization BEFORE UPDATE ON call_ledger WHEN NEW.state='{state}' BEGIN SELECT RAISE(ABORT, 'authorization fixture failure'); END;")).unwrap();
            }
            ctx.set_db(db);
        }
        executor.register_actor(root.clone(), ctx);
        let route = route_key(42, 3);
        let (edge, mut ready) = LedgerEdge::new();
        edge.calls.lock().unwrap().insert(
            (route, 78),
            LedgerCall {
                root: root.clone(),
                key,
                shell: true,
                detached: false,
                detach_ready: None,
                withdrawn: None,
                yieldable: None,
                yielded: false,
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        let reverse = ReverseCorrKey { route, corr: 100 };
        let mut asks = HashMap::from([(reverse, pending_ask(&root))]);
        let allow = || DecodedFrame {
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            parsed_body: Default::default(),
            frame: Frame::build(
                FrameType::Response,
                control_flags(),
                42,
                3,
                100,
                br#"{"decision":"allow"}"#.to_vec(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        assert!(edge.authorize(allow(), &asks, &executor).is_ok());
        assert!(edge.authorize(allow(), &asks, &executor).is_ok());
        let failure = tokio::time::timeout(Duration::from_secs(30), ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failure.frame.header.ty, FrameType::Error);
        assert_eq!(failure.frame.header.corr, 100);
        let error: Value = serde_json::from_slice(&failure.frame.body).unwrap();
        assert_eq!(error["code"], "database_unavailable");
        let identity =
            test_support::route_identity_with_trust(&root, "authorization", BindTrust::Untrusted);
        let routes = HashMap::from([(route, identity)]);
        let (writer, mut replies) = tokio::sync::mpsc::channel(8);
        let (bash_tx, mut bash_rx) = tokio::sync::mpsc::channel(8);
        let (touch_tx, _) = tokio::sync::mpsc::channel(8);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let mut live = HashMap::new();
        let mut cancels = HashMap::new();
        let shutdown = Arc::new(Notify::new());
        let dispatch: DispatchFn =
            |_, _| panic!("failed authorization must never dispatch a command");
        handle_bash_elicitation_reply(
            &writer,
            &failure.frame,
            true,
            &mut asks,
            &routes,
            &mut live,
            &executor,
            &shutdown,
            &bash_tx,
            &touch_tx,
            &metrics,
            &mut cancels,
            dispatch,
        )
        .await
        .unwrap();
        assert!(asks.is_empty());
        let reply = replies.recv().await.unwrap();
        assert_eq!(reply.header.corr, 78);
        let body: Value = serde_json::from_slice(reply.body()).unwrap();
        assert_eq!(body["isError"], true);
        assert!(body["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("could not be durably recorded"));
        handle_bash_elicitation_reply(
            &writer,
            &failure.frame,
            true,
            &mut asks,
            &routes,
            &mut live,
            &executor,
            &shutdown,
            &bash_tx,
            &touch_tx,
            &metrics,
            &mut cancels,
            dispatch,
        )
        .await
        .unwrap();
        assert!(replies.try_recv().is_err());
        assert!(bash_rx.try_recv().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), ready.recv())
                .await
                .is_err(),
            "duplicate allows have one authorization completion"
        );
    }

    #[tokio::test]
    async fn failed_prepared_authorization_resolves_one_ask_without_execution() {
        authorization_failure("first-transition").await;
    }
    #[tokio::test]
    async fn failed_dispatch_transition_resolves_one_ask_without_execution() {
        authorization_failure("second-transition").await;
    }
    #[tokio::test]
    async fn missing_authorization_database_resolves_one_ask_without_execution() {
        authorization_failure("missing-db").await;
    }
}
