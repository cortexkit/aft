//! The v1 catalog and admission boundary, separate from plugin tool forwarding.

#[cfg(test)]
use crate::bash_background::TaskIdentityAuth;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
use cortexkit_role_tool_provider::call::SchemaPin;
use cortexkit_role_tool_provider::{
    call::check_versioned_call,
    catalog::{
        composition_digest, schema_digest, select_direct, select_tools_omitting,
        system_text_digest, CatalogAnswer, CatalogRequest, CatalogTextOverride, CatalogTool, Reply,
        SystemTextAnswer,
    },
    errors, OUTPUT_READ_TOOL_TAG,
};
use serde_json::{json, Value};
use subc_protocol::scope::ScopeKind;
use subc_protocol::ErrorBody;

use super::{manifest, memory_owners::schema_memory};
use crate::hashline::integration::RegistrationRequest;

pub(super) mod admission_close;
mod late_results;
pub(super) use late_results::project_free_custody;
use late_results::{late_custody_request, run_late_custody};
mod argument_checker;
mod clear_meaning;
pub(super) use clear_meaning::settle_arguments;
mod attach;
mod catalog_contract;
mod mcp_catalog;
#[cfg(test)]
pub(super) use catalog_contract::describe;
pub(super) use catalog_contract::{
    describe_with_overrides, supports_reply_custody, validate_catalog_request,
    validate_catalog_request_with_default,
};
pub(super) use mcp_catalog::admit_host_catalog;
mod call_log;
mod catalog_guides;
pub(super) mod description_parts;
mod offered_schemas;
use offered_schemas::offered_tools;
pub(super) use offered_schemas::tools_for_session;
#[cfg(test)]
use offered_schemas::tools_for_session_with_local_secrets;
mod guidance;
mod ledger_admission;
pub(super) use ledger_admission::LedgerPrerequisites;
mod ledger_settlement;
mod ledger_stop;
pub(super) use ledger_stop::{LedgerStop, LedgerStopOutcome};
mod route_order;
mod runner_edit_mode;
pub(super) use route_order::retained_memory as route_order_memory;
pub(super) use runner_edit_mode::{head_catalog_key, record_runner_head_edit_mode};
mod shell_detaches;
pub(super) mod text_overrides;
pub(super) mod versions;
pub(super) use shell_detaches::ShellDetaches;
#[cfg(test)]
mod guidance_text_tests;
#[cfg(test)]
mod late_results_tests;
#[cfg(test)]
mod ledger_edge_tests;
#[path = "remote_pins.rs"]
pub(super) mod remote_pins;

#[cfg(test)]
thread_local! {
    static ADMISSION_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRole {
    Legacy,
    ToolProviderV1,
}

/// Only an explicit bind declaration selects v1; a call's pins and harness do not.
/// The daemon forwards the consumer's route-open `role_versions` unchanged.
pub(super) fn route_role(
    versions: Option<&BTreeMap<String, String>>,
) -> Result<RouteRole, ErrorBody> {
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

pub(super) fn recognized_operation(op: &str) -> bool {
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
            return Ok((false, None));
        };
        let begin = || {
            if identity
                .run_scope
                .get()
                .is_some_and(|scope| scope.revoked())
            {
                return Ok((false, None));
            }
            crate::db::call_ledger::begin_approved_committed(&conn, key)
                .map_err(|error| error.to_string())
        };
        let live_begin = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(begin),
            None => Some(begin()),
        };
        ctx.bash_background()
            .with_live_scope(stamp, live_begin)
            .flatten()
            .unwrap_or(Ok((false, None)))
    })();
    match started {
        Ok((true, journal)) => {
            crate::db::store_journal::append(journal);
            Ok(())
        }
        result => Err(crate::context::AppContext::explain_damage(
            crate::protocol::Response::error(
                request_id,
                "database_unavailable",
                match result {
                    Err(error) => error,
                    _ => "Durable authorization transition was not applied".to_owned(),
                },
            ),
        )),
    }
}

/// Record that a call starts after a person's answer. While the card was open,
/// a held reply had put the call back into the state that a withdrawal may end.
/// If it stayed there, a restart would say that the running command never
/// started, and a withdrawal would report success without stopping it.
/// A call whose reply was not held has started already. One that was withdrawn
/// or whose scope ended meanwhile is refused.
pub(super) fn begin_answered_call(
    ctx: &crate::context::AppContext,
    key: &crate::db::call_ledger::Key,
    request_id: &str,
    identity: &super::RouteIdentity,
) -> Result<(), crate::protocol::Response> {
    let row = ctx.db().and_then(|db| {
        let conn = db.lock().ok()?;
        crate::db::call_ledger::get(&conn, key).ok()
    });
    if row.is_some_and(|row| {
        row.is_none_or(|row| row.state == crate::db::call_ledger::State::DispatchStarted)
    }) {
        return Ok(());
    }
    begin_approved_call(ctx, key, request_id, identity)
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

/// Each tool's name and capability tag. No tool limits what a person's hook may
/// do with its result: AFT leaves `result_ops` out of every entry, which accepts
/// `prepend`, `append` and `replace`. A `replace` still needs the person's grant
/// for that module and tool, which the runner checks.
pub(super) const METADATA: &[(&str, &str)] = &[
    ("bash", "shell.exec/v1"),
    ("powershell", "shell.exec/v1"),
    ("read", "code.read/v1"),
    ("write", "code.edit/v1"),
    ("edit", "code.edit/v1"),
    ("patch", "code.edit/v1"),
    ("grep", "code.search/v1"),
    ("glob", "code.files/v1"),
    ("search", "code.search/v1"),
    ("outline", "code.outline/v1"),
    ("zoom", "code.outline/v1"),
    ("inspect", "code.diagnostics/v1"),
    ("callgraph", "code.callgraph/v1"),
    ("conflicts", "aft:git.conflicts/v1"),
    ("ast_search", "aft:code.ast_grep/v1"),
    ("ast_replace", "code.edit/v1"),
    ("delete", "code.edit/v1"),
    ("move", "code.edit/v1"),
    ("safety", "code.edit/v1"),
    ("bash_status", "shell.exec/v1"),
    ("bash_kill", "shell.exec/v1"),
    ("bash_write", "shell.exec/v1"),
];

#[cfg(test)]
pub(super) fn tools(disabled: &[String], powershell_available: bool) -> Vec<CatalogTool> {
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
pub(crate) enum CatalogPreset {
    /// A primary session: every tool, with the wording the catalog always had.
    Head,
    /// A delegated worker: the head tools plus `bash_watch`. The bash text says
    /// whether a completion can wake the worker when the catalog is fetched.
    Worker,
    /// A read-only session: only the tools that read or search code.
    Reader,
}

impl CatalogPreset {
    pub(crate) const ALL: [Self; 3] = [Self::Head, Self::Worker, Self::Reader];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Worker => "worker",
            Self::Reader => "reader",
        }
    }

    /// Resolves a requested preset. An unknown one is refused by name, never
    /// guessed; `field` is the request member that named it.
    pub(crate) fn parse(field: &str, preset: Option<&str>) -> Result<Self, ErrorBody> {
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
pub(crate) const READER_TOOLS: &[&str] = &[
    "read",
    "grep",
    "glob",
    "search",
    "outline",
    "zoom",
    "callgraph",
    "inspect",
];

/// The tools that open the files in which a runner saved the whole text of a
/// tool result it had to cut. A runner saves one only for a session that is
/// offered a tool with this tag. Like every tag it describes the tool and is
/// no part of its pin.
const OUTPUT_READ_TOOLS: [&str; 3] = ["read", "grep", "bash"];

/// The settings a runner head's catalog follows, so it is offered what an
/// OpenCode plugin head on the same settings registers. They are read from the
/// project's resolved configuration when the catalog is fetched, and change
/// nothing in a catalog whose request names no model, except for sandbox
/// escape, which follows the session's shell even without a model, and local
/// secrets, which gate bash in every catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeadSettings {
    /// `bash.background`: the plugin registers `bash_watch` only while it is on.
    pub(crate) background_bash: bool,
    /// `edit_mode: "hashline"`: `edit` takes a hashline patch and `read` mints
    /// the tags it addresses.
    pub(crate) hashline: bool,
    /// `bash.rewrite`: rewritten `cat`/`head`/`tail` commands mint hashline
    /// tags too, so the hashline wording names them only while it is on.
    pub(crate) bash_rewrite: bool,
    pub(crate) local_secrets: bool,
    pub(crate) escape_sandbox: bool,
    /// Whether the catalog marks the tools that open saved tool outputs (see
    /// `RouteIdentity::catalog_marks_saved_outputs`).
    pub(crate) saved_outputs: bool,
    /// Whether the catalog is for a code program. A head's program is offered
    /// `bash_watch` like a runner head, although its request names no model.
    pub(crate) program: bool,
}

impl HeadSettings {
    pub(crate) fn from_config(config: &crate::config::Config) -> Self {
        Self {
            background_bash: config.experimental_bash_background,
            hashline: config.hashline_enabled,
            bash_rewrite: config.experimental_bash_rewrite,
            local_secrets: crate::local_secret::setting::enabled(config),
            escape_sandbox: false,
            saved_outputs: true,
            program: false,
        }
    }
}

/// Metadata for tools only a non-head preset serves. They are not in the
/// module manifest (the HELLO surface and every legacy consumer stay as they
/// were), so they are listed apart from [`METADATA`].
pub(super) const PRESET_ONLY_METADATA: &[(&str, &str)] = &[("bash_watch", "shell.exec/v1")];

mod confined;
mod local_secrets;
pub(super) use local_secrets::local_secret_argument_refusal;

// Schemas and semantics are embedded in the executable. Host availability and
// disabled-tool policy select from this immutable catalog; they do not change
// its schemas, so neither digests nor validators need request-scoped rebuilding.
struct ServedTool {
    catalog: CatalogTool,
    /// The same entry with bash's `runon` argument, served only to a session
    /// that may run commands remotely.
    with_runon: Option<CatalogTool>,
    /// The same entry with the `ref` (git revision) argument of read, outline
    /// and zoom, served only to a session whose `revision_reads` is on.
    /// Admission validates those calls against it, and the command refuses
    /// `ref` by name when the setting is off.
    with_ref: Option<CatalogTool>,
    with_local_secrets: [Option<CatalogTool>; 2],
    /// Local and remote bash catalogs for sessions that cannot escape. The
    /// validator still accepts escape so a stale caller gets the usual refusal.
    without_escape: Option<(CatalogTool, Option<CatalogTool>)>,
    /// The local-secret bash catalogs (local, remote) for sessions that cannot
    /// escape the sandbox.
    without_escape_local_secrets: [Option<CatalogTool>; 2],
    /// Filled by module preparation, not by catalog discovery. Metadata only
    /// needs schemas and digests; compiling call validators can be much slower.
    validator: OnceLock<jsonschema::Validator>,
}

impl ServedTool {
    fn maximal(&self) -> &CatalogTool {
        self.with_local_secrets[1]
            .as_ref()
            .unwrap_or_else(|| self.without_local_secrets())
    }

    fn without_local_secrets(&self) -> &CatalogTool {
        self.with_runon
            .as_ref()
            .or(self.with_ref.as_ref())
            .unwrap_or(&self.catalog)
    }
}

static SERVED_TOOLS: [OnceLock<Vec<ServedTool>>; 3] = [const { OnceLock::new() }; 3];

fn build_served_tools(preset: CatalogPreset) -> Vec<ServedTool> {
    build_tools(preset)
        .into_iter()
        .map(|(catalog, with_runon, with_ref, with_local_secrets)| {
            let hide = |tool: &CatalogTool| {
                let mut tool = tool.clone();
                tool.input_schema["properties"]
                    .as_object_mut()
                    .expect("bash schema has properties")
                    .remove("escape_sandbox");
                tool.schema_digest = schema_digest(&tool.input_schema).expect("bash schema");
                tool
            };
            let is_bash = catalog.name == "bash";
            let without_escape = is_bash.then(|| (hide(&catalog), with_runon.as_ref().map(hide)));
            let without_escape_local_secrets = if is_bash {
                [&with_local_secrets[0], &with_local_secrets[1]].map(|tool| tool.as_ref().map(hide))
            } else {
                [None, None]
            };
            ServedTool {
                catalog,
                with_runon,
                with_ref,
                with_local_secrets,
                without_escape,
                without_escape_local_secrets,
                validator: OnceLock::new(),
            }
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
            #[cfg(test)]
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
                        let tool = served.maximal();
                        #[cfg(test)]
                        ADMISSION_WORK.with(|count| {
                            let (catalogs, validators) = count.get();
                            count.set((catalogs, validators + 1));
                        });
                        let validator = schema_memory::measured(|| {
                            argument_checker::compile(&versions::validator_schema(tool))
                                .expect("embedded schemas are valid JSON schemas")
                        });
                        #[cfg(test)]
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
pub(super) fn prepare_admission() {
    LazyLock::force(&ADMISSION_READY);
}

#[cfg(test)]
static VALIDATORS_COMPILED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
type ValidatorBuildGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(test)]
static VALIDATOR_BUILD_GATE: Mutex<Option<ValidatorBuildGate>> = Mutex::new(None);

fn served_tools(preset: CatalogPreset) -> &'static [ServedTool] {
    SERVED_TOOLS[match preset {
        CatalogPreset::Head => 0,
        CatalogPreset::Worker => 1,
        CatalogPreset::Reader => 2,
    }]
    .get_or_init(|| schema_memory::measured(|| build_served_tools(preset)))
}

type ServedVariants = (
    CatalogTool,
    Option<CatalogTool>,
    Option<CatalogTool>,
    [Option<CatalogTool>; 2],
);

fn build_tools(preset: CatalogPreset) -> Vec<ServedVariants> {
    #[cfg(test)]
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
            let schema = if tool.name == "bash" {
                manifest::catalog_tool_schema(&tool.name)
            } else {
                tool.schema
            };
            (tool.name, schema, description)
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
            let with_local_secrets = [false, true].map(|remote_runs| {
                manifest::local_secret_tool(preset_name, &name, remote_runs)
                    .map(|(schema, description)| entry(schema, description))
            });
            (
                entry(schema, description),
                with_runon,
                with_ref,
                with_local_secrets,
            )
        })
        .collect()
}

/// The basic tool of an app that the served tool `name` replaces. A plugin in a
/// person's own app hides the app's tool for it; tools without one stand beside.
fn stands_in_for(name: &str) -> Option<&str> {
    match name {
        "read" | "write" | "edit" | "patch" | "grep" | "glob" => Some(name),
        "bash" | "powershell" => Some("shell"),
        _ => None,
    }
}

/// A tool's capability tags before the catalog applies session-specific gates.
pub(super) fn catalog_capability_tags(name: &str) -> impl Iterator<Item = &'static str> {
    let &(_, tag) = METADATA
        .iter()
        .chain(PRESET_ONLY_METADATA)
        .find(|(known, _)| *known == name)
        .unwrap_or_else(|| panic!("add capability metadata for tool `{name}`"));
    Some(tag).filter(|tag| !tag.is_empty()).into_iter().chain(
        OUTPUT_READ_TOOLS
            .contains(&name)
            .then_some(OUTPUT_READ_TOOL_TAG),
    )
}

/// One catalog entry: `schema` without its root description, the call modes
/// and capability tags `name` is served with, and `description`.
fn catalog_entry(
    name: &str,
    semantics: u64,
    mut schema: Value,
    description: Option<String>,
) -> CatalogTool {
    schema
        .as_object_mut()
        .expect("tool schemas are objects")
        .remove("description");
    let digest = schema_digest(&schema).expect("embedded schema has a structural digest");
    let mut entry =
        CatalogTool::new(name, digest, semantics, schema).with_version(versions::version(name));
    let mut modes = vec![
        cortexkit_role_tool_provider::CallMode::Classic,
        cortexkit_role_tool_provider::CallMode::Codemode,
    ];
    if matches!(
        name,
        "read" | "grep" | "glob" | "search" | "outline" | "zoom" | "callgraph"
    ) {
        modes.push(cortexkit_role_tool_provider::CallMode::Flow);
    }
    entry.modes = Some(modes);
    entry
        .capabilities
        .extend(catalog_capability_tags(name).map(str::to_owned));
    entry.description = description;
    if super::fork_call::READ_ONLY_TOOLS.contains(&name) {
        entry = entry.with_read_only();
    }
    entry
}

/// The entries a runner head is served in place of, or beside, the `head`
/// preset's own when its catalog request names a model.
/// Like the preset tables they are fixed at build time, so their digests and
/// validators never need request-scoped rebuilding.
struct RunnerHeadTools {
    /// `bash_watch` with the OpenCode plugin's head wording and arguments, less
    /// its async watches, which a catalog caller has no channel to receive.
    bash_watch: ServedTool,
    /// The hashline `edit` arm, served when the session's edit mode is
    /// `hashline`. Its description is composed per catalog, because it names
    /// only the tools that catalog serves.
    hashline_edit: ServedTool,
}

static RUNNER_HEAD_TOOLS: LazyLock<RunnerHeadTools> = LazyLock::new(|| {
    let served = |catalog: CatalogTool| ServedTool {
        catalog,
        with_runon: None,
        with_ref: None,
        with_local_secrets: [None, None],
        without_escape: None,
        without_escape_local_secrets: [None, None],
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

#[cfg(test)]
pub(super) fn catalog(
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
#[cfg(test)]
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
#[cfg(test)]
pub(super) fn catalog_for_session_with(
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

#[cfg(test)]
impl HeadSettings {
    /// What a project with no AFT configuration resolves to: background bash
    /// and bash rewriting on, the default edit mode.
    pub(crate) const UNCONFIGURED: Self = Self {
        background_bash: true,
        hashline: false,
        bash_rewrite: true,
        local_secrets: false,
        escape_sandbox: false,
        saved_outputs: true,
        program: false,
    };
}

#[cfg(test)]
thread_local! {
    pub(super) static CATALOG_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Render validated arguments under the session's resolved remote policy and
/// blocking wait limit. Only remotely enabled sessions see bash's `runon`
/// argument, and only sessions with `revision_reads` on see `ref`. A runner
/// head's catalog follows the settings of a default configuration here; a
/// project route renders with its own through [`catalog_for_route_with_override`].
pub(super) fn catalog_for_request(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    worker_wait_max_ms: u64,
) -> Result<Value, ErrorBody> {
    catalog_for_route_with_override(
        request,
        preset,
        disabled,
        powershell_available,
        (runon, revision_reads),
        worker_wait_max_ms,
        (false, false, false, ""),
        HeadSettings::from_config(&crate::config::Config::default()),
        None,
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

pub(super) struct RenderedCatalog {
    pub(super) answer: Value,
    pub(super) registration: Option<RegistrationRequest>,
    pub(super) bash_in_catalog: bool,
}

#[cfg(test)]
pub(super) fn catalog_for_route(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    offers: (bool, bool),
    worker_wait_max_ms: u64,
    confined: bool,
    head: HeadSettings,
) -> Result<RenderedCatalog, ErrorBody> {
    catalog_for_route_with_override(
        request,
        preset,
        disabled,
        powershell_available,
        offers,
        worker_wait_max_ms,
        (confined, false, false, ""),
        head,
        None,
    )
}

/// Render a project route's catalog under that project's `head` settings,
/// confined to the project root when `confined`. For a runner head the reply
/// also carries the hashline registration its edit and read tools need (see
/// [`record_runner_head_edit_mode`]); any other catalog carries `None`.
pub(super) fn catalog_for_route_with_override(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    offers: (bool, bool),
    worker_wait_max_ms: u64,
    (confined, custody, personal, harness): (bool, bool, bool, &str),
    head: HeadSettings,
    text_override: Option<&text_overrides::Selection>,
) -> Result<RenderedCatalog, ErrorBody> {
    let host_tools = mcp_catalog::presetless_tools(harness, request.preset.as_deref());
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
            personal,
            custody,
            awaited_work: preset == CatalogPreset::Worker && super::awaited_work::available(),
            host_tools,
            head,
        },
        text_override,
    )
}

pub(super) fn catalog_for_rich_ui_request(
    request: CatalogRequest,
    preset: CatalogPreset,
    disabled: &[String],
    revision_reads: bool,
    worker_wait_max_ms: u64,
    (confined, harness): (bool, &str),
    head: HeadSettings,
    text_override: Option<&text_overrides::Selection>,
) -> Result<Value, ErrorBody> {
    let host_tools = mcp_catalog::presetless_tools(harness, request.preset.as_deref());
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
            personal: false,
            custody: false,
            awaited_work: false,
            host_tools,
            head,
        },
        text_override,
    )
    .map(|rendered| rendered.answer)
}

/// The plugin spelling previously served in a model-aware head catalog.
fn legacy_head_tool_alias(name: &str) -> Option<&'static str> {
    // The configuration key still names OpenCode 1's slot.
    if name == "patch" {
        return None;
    }
    crate::tool_gate::canonical_tool_name(name).filter(|alias| *alias != name)
}

#[derive(Clone, Copy)]
struct RenderOptions {
    confined: bool,
    rich_ui: bool,
    /// A person's own chat in an app that has tools of its own.
    personal: bool,
    custody: bool,
    awaited_work: bool,
    host_tools: Option<&'static [&'static str]>,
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
pub(crate) fn model_uses_patch(model_id: &str) -> bool {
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
fn hashline_tag_source_sentence(bash_rewrites: bool, serves: impl Fn(&str) -> bool) -> String {
    let rewrites = if bash_rewrites {
        " (and accepted AFT `cat`/`head`/`tail` rewrites)"
    } else {
        ""
    };
    let look_alikes: Vec<String> = ["zoom", "outline", "grep", "search"]
        .into_iter()
        .filter(|name| serves(*name))
        .map(|name| format!("`{name}`"))
        .collect();
    let not_sources = match look_alikes.len() {
        0 => String::new(),
        1 => format!("{} and conflict snippets do not. ", look_alikes[0]),
        _ => format!("{}, and conflict snippets do not. ", look_alikes.join(", ")),
    };
    format!(
        "Only `read`{rewrites} mint hashline tags. {not_sources}After navigation, call `read` on every file and range the patch addresses."
    )
}

/// Hashline patch grammar, with the tag-source rule only when `read` is offered.
fn hashline_edit_description(sentence: Option<&str>) -> String {
    let (grammar, _) = crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION
        .rsplit_once("\n- ")
        .expect("the hashline description ends with its tag-source rule");
    match sentence {
        Some(sentence) => format!("{grammar}\n- {sentence}"),
        None => grammar.to_owned(),
    }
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
    text_override: Option<&text_overrides::Selection>,
) -> Result<RenderedCatalog, ErrorBody> {
    let digest_only = request.digest_only == Some(true);
    let (mut answer, registration, omitted) = render_catalog_answer(
        request,
        preset,
        disabled,
        powershell_available,
        offers,
        worker_wait_max_ms,
        options,
        text_override,
    )?;
    if !options.head.saved_outputs || options.rich_ui {
        for tool in &mut answer.tools {
            tool.capabilities.retain(|tag| tag != OUTPUT_READ_TOOL_TAG);
        }
    }
    if options.personal {
        answer
            .tools
            .retain(|tool| super::personal_permissions::tool(&tool.name).is_some());
        for tool in &mut answer.tools {
            let schema = &mut tool.input_schema;
            if let Some(properties) = schema["properties"].as_object_mut() {
                properties.retain(|name, _| !super::personal_permissions::unoffered_argument(name));
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|name| {
                    !name
                        .as_str()
                        .is_some_and(super::personal_permissions::unoffered_argument)
                });
            }
            tool.schema_digest = schema_digest(schema).expect("personal tool schema");
            if let Some(basic) = stands_in_for(&tool.name) {
                tool.capabilities
                    .push(format!("aft:stands_in.{basic}/v1").into());
            }
        }
    }
    let bash_in_catalog = answer.tools.iter().any(|tool| tool.name == "bash");
    if let Some(selected) = text_override {
        answer =
            answer.with_text_override(CatalogTextOverride::new(&selected.name, &selected.digest));
    }
    let mut answer = serde_json::to_value(answer).expect("catalog is JSON");
    let digest = catalog_content_digest(answer.clone(), preset);
    let answer = if digest_only {
        json!({"generation": digest, "catalog_digest": digest})
    } else {
        answer["generation"] = json!(digest);
        answer["catalog_digest"] = json!(digest);
        // Unserved names describe the request, not the catalog content.
        if let Some(omitted) = omitted {
            answer["omitted"] = json!(omitted);
        }
        answer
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
    selection: Option<&text_overrides::Selection>,
) -> Result<
    (
        CatalogAnswer,
        Option<RegistrationRequest>,
        Option<Vec<String>>,
    ),
    ErrorBody,
> {
    #[cfg(test)]
    CATALOG_RENDERS.set(CATALOG_RENDERS.get() + 1);
    let text_override = selection.map(|selected| selected.text.as_ref());
    let (runon, revision_reads) = offers;
    let mut answer = CatalogAnswer::new("", "").with_tools(offered_tools(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
        options.head.escape_sandbox,
        options.head.local_secrets,
    ));
    let model = requested_model_id(&request);
    if let Some(model) = model {
        let uses_patch = model_uses_patch(model);
        answer
            .tools
            .retain(|tool| model_keeps(&tool.name, uses_patch));
    }
    // Managed heads need a model to opt into these settings. A personal
    // catalog replaces the legacy AFT tools even before model selection.
    let runner_head = preset == CatalogPreset::Head && (model.is_some() || options.personal);
    if runner_head || (options.head.program && preset == CatalogPreset::Head) {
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
    let mut worker_watch = false;
    if options.rich_ui {
        // Head catalogs normally omit the worker-only watch tool. A UI may
        // observe an existing task without gaining permission to start one.
        if preset == CatalogPreset::Head
            && !answer.tools.iter().any(|tool| tool.name == "bash_watch")
        {
            worker_watch = true;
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
    }
    if options.confined {
        confined::narrow(&mut answer.tools, preset);
    }
    if let Some(tools) = options.host_tools {
        answer
            .tools
            .retain(|tool| tools.contains(&tool.name.as_str()));
    }
    // A runner head's edit mode follows the same rule as a plugin session's:
    // hashline edits need the configured mode, an `edit` to take the patch
    // and a tagged `read` to mint the tags it addresses.
    let registration = runner_head.then(|| RegistrationRequest {
        configured_enabled: options.head.hashline,
        edit_slot_survives: answer.tools.iter().any(|tool| tool.name == "edit"),
        read_slot_survives: answer.tools.iter().any(|tool| tool.name == "read"),
    });
    let hashline_enabled = registration.is_some_and(|registration| registration.effective());
    if hashline_enabled {
        for tool in &mut answer.tools {
            if tool.name == "edit" {
                *tool = RUNNER_HEAD_TOOLS.hashline_edit.catalog.clone();
            }
        }
    }
    versions::prepare_catalog(&mut answer.tools);
    use cortexkit_role_tool_provider::reply_custody::ExecutionMode;
    for tool in &mut answer.tools {
        tool.remote = super::remote_calls::catalog_serves_remotely(preset, tool);
        tool.execution_mode = Some(
            match crate::host_tool_names::tool_execution_mode(&tool.name) {
                subc_protocol::manifest::ExecutionMode::Pure => ExecutionMode::Pure,
                subc_protocol::manifest::ExecutionMode::Mutating => ExecutionMode::Mutating,
                subc_protocol::manifest::ExecutionMode::Unfenceable => ExecutionMode::Unfenceable,
            },
        );
        #[cfg(feature = "test-hooks")]
        if tool.name == "write"
            && std::env::var_os("AFT_TEST_CONFORMANCE_CUSTODY_PURE")
                .is_some_and(|path| std::path::Path::new(&path).is_file())
        {
            tool.execution_mode = Some(ExecutionMode::Pure);
        }
    }
    declare_result_format(&mut answer.tools, super::result_body::DECLARE_RESULT_FORMAT);
    catalog_contract::declare_session_capabilities(&mut answer, options.custody);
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
    let direct = request.params.contains_key("direct");
    let mut omitted = None;
    let mut select = |tools: &mut Vec<CatalogTool>| -> Result<bool, ErrorBody> {
        let selection = select_tools_omitting(&request.params, tools)?;
        let selected = if direct {
            select_direct(&request.params, &selection.tools)?
        } else {
            selection.tools
        };
        omitted = selection.omitted;
        let narrowed = selected.len() != tools.len();
        *tools = selected.into_iter().cloned().collect();
        Ok(narrowed)
    };
    let legacy_name = |name: &str| {
        if runner_head || options.rich_ui || options.confined {
            legacy_head_tool_alias(name)
        } else {
            None
        }
    };
    let mut narrowed =
        text_override.is_some_and(|text| text.hide_tools(&mut answer.tools, legacy_name));
    // Keep the existing direct catalog when no override is selected. With an
    // override, render the full visible entries before filtering either list.
    let select_before_text = direct && text_override.is_none();
    if select_before_text {
        narrowed |= select(&mut answer.tools)?;
    }
    let hashline_tags = if hashline_enabled {
        let serves = |name: &str| answer.tools.iter().any(|tool| tool.name == name);
        let sentence = serves("read").then(|| {
            // Keep full replies byte-identical: the tag rule always included grep.
            hashline_tag_source_sentence(serves("bash") && options.head.bash_rewrite, |name| {
                (!narrowed && name == "grep") || serves(name)
            })
        });
        if let Some(edit) = answer.tools.iter_mut().find(|tool| tool.name == "edit") {
            edit.description = Some(hashline_edit_description(sentence.as_deref()));
        }
        sentence
    } else {
        None
    };
    description_parts::CatalogDescriptions {
        preset,
        runon,
        revision_reads,
        local_secrets: options.head.local_secrets,
        confined: options.confined,
        hashline: hashline_enabled,
        worker_watch,
        awaited_work: options.awaited_work,
    }
    .render(&mut answer.tools);
    let selects_tools = request.params.contains_key("tools");
    if selects_tools && !select_before_text {
        narrowed |= select(&mut answer.tools)?;
    }
    let served_names = text_override.map(|_| {
        answer
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    });
    let served = served_names
        .as_ref()
        .map(|names| names.iter().map(String::as_str).collect::<Vec<_>>());
    let mut references = served
        .as_deref()
        .map(text_overrides::OverrideReferences::new);
    if let (Some(text_override), Some(references)) = (text_override, references.as_mut()) {
        text_override.replace_tool_text(&mut answer.tools, references, legacy_name);
    }
    if selects_tools {
        let mut guides = catalog_guides::for_tools(&answer.tools, hashline_enabled);
        if let (Some(selected), Some(references)) = (selection, references.as_mut()) {
            selected.replace_guides(&mut guides, references);
        }
        if options.confined {
            guides
                .values_mut()
                .for_each(|guide| confined::trim(&mut guide.guide));
        }
        answer = answer.with_capability_guides(guides);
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
        let served = |name: &str| {
            names
                .iter()
                .find(|served| **served == name)
                .map(|name| name.to_string())
        };
        let system_text = text_override.map(|text| &text.system_text);
        let mut text = guidance::render_with_overrides(
            preset,
            request.facts.as_ref(),
            &served,
            worker,
            if narrowed {
                None
            } else {
                hashline_tags.as_deref()
            },
            system_text,
        );
        if options.confined {
            confined::trim(&mut text);
        }
        if let (Some(system_text), Some(references)) = (system_text, references.as_mut()) {
            for replacement in system_text
                .values()
                .filter(|replacement| text.contains(*replacement))
            {
                references.observe(replacement);
            }
        }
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
    if let (Some(selected), Some(references)) = (selection, references) {
        references.warn(selected);
    }
    Ok((answer, registration, omitted))
}

fn catalog_content_digest(mut content: Value, preset: CatalogPreset) -> String {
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
#[cfg(test)]
pub(super) fn admit(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    route_scope: Option<ScopeKind>,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
) -> Result<CallerRole, ErrorBody> {
    admit_for_session(
        call,
        route_scope,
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
    route_scope: Option<ScopeKind>,
    disabled: &[String],
    powershell_available: bool,
    session: &str,
    trusted: bool,
    hashline_route: bool,
) -> Result<CallerRole, ErrorBody> {
    check_versioned_call(call)?;
    // A native completion ack is plumbing, not a model call, so it runs as
    // on an unscoped route whatever the route's scope.
    let route_scope = route_scope.filter(|_| !native_completion_ack(&call.name));
    let role = resolve_caller_role(call.preset.as_deref(), route_scope, false)?;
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

const SCOPED_PRESET_REFUSAL_WINDOW: Duration = Duration::from_secs(60);
const SCOPED_PRESET_REFUSAL_STATE_LIMIT: usize = 256;

#[derive(Default)]
struct RefusalLogState {
    last_logged_at: Option<Instant>,
    suppressed: u64,
}

static SCOPED_PRESET_REFUSALS: LazyLock<Mutex<HashMap<(String, String), RefusalLogState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
static SCOPED_PRESET_REFUSAL_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Admit a provider call with the route identity available for refusal diagnostics.
pub(super) fn admit_on_route(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    route_scope: Option<ScopeKind>,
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
        route_scope,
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

fn admit_on_route_at(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    route_scope: Option<ScopeKind>,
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
        route_scope,
        disabled,
        powershell_available,
        session,
        trusted,
        hashline_route,
    );
    if route_scope.is_some()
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

fn log_scoped_preset_refusal_at(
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
        tracing::warn!(
            reason = "missing_preset", suppressed_count = suppressed,
            session_id = session, root_path = %root,
            "repeated tool call refusals were suppressed"
        );
    }
    tracing::warn!(
        reason = "missing_preset", tool, session_id = session, root_path = %root, channel,
        "tool call refused because the scoped route requires a preset"
    );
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

/// Saves a tool's native error for settlement, because a reply to an untrusted
/// route omits the code. Settlement ignores a saved `ok`, so a success needs no
/// write, except to replace an error: `may_follow_error` says an earlier run of
/// this call may have saved one, as a run that asked for permission does.
pub(super) fn note_native_outcome(
    ctx: &crate::context::AppContext,
    key: Option<&crate::db::call_ledger::Key>,
    response: &crate::protocol::Response,
    may_follow_error: bool,
) {
    if response.success && !may_follow_error {
        return;
    }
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

/// How often a kept yield looks whether its call has begun to wait: often while
/// the runner still waits for the answer, then less often.
const KEPT_YIELD_POLL: Duration = Duration::from_millis(50);
const KEPT_YIELD_LATE_POLL: Duration = Duration::from_millis(250);

/// A kept yield ends with its call. This only bounds one whose call is never
/// removed.
const KEPT_YIELD_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// A yield's decision, and the call it took over to answer.
struct TriedYield {
    answer: super::call_yield::YieldAnswer,
    handed_back: Option<(u64, super::drain::BashDetachTarget)>,
    held_watch: Option<(
        u64,
        std::sync::Arc<crate::commands::bash_watch::YieldSignal>,
    )>,
}

impl TriedYield {
    fn not_waiting(&self) -> bool {
        use super::call_yield::{NotYieldable, YieldAnswer};
        self.answer == YieldAnswer::NotYieldable(NotYieldable::NotWaiting)
    }
}

pub struct LedgerEdge {
    calls: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), LedgerCall>>,
    call_log: call_log::CallLog,
    received: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), ReceivedCall>>,
    waiting: std::sync::Mutex<std::collections::HashMap<(super::RouteChannel, u64), LedgerWait>>,
    authorizing: std::sync::Mutex<std::collections::HashSet<super::ReverseCorrKey>>,
    ready: tokio::sync::mpsc::UnboundedSender<super::DecodedFrame>,
    // How long a yield waits for its call's admission before it is answered.
    yield_admission_wait: Duration,
    /// Calls whose yield came before they waited; each is let go once it does.
    kept_yields: std::sync::Mutex<
        std::collections::HashSet<(super::RouteChannel, crate::db::call_ledger::Key)>,
    >,
    attachers: attach::Attachers,
    #[cfg(test)]
    handoff_gate: Option<std::sync::Arc<AdmissionHandoffGate>>,
    #[cfg(test)]
    attach_wait_without_poll: std::sync::OnceLock<tokio::sync::Notify>,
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
    yieldable: Option<super::call_yield::YieldableTool>,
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
    /// AFT began to drain while the call was still being recorded. The
    /// recording task answers it, once it knows whether a row has to go.
    drained: bool,
    stop_report: Option<tokio::sync::oneshot::Sender<LedgerStopOutcome>>,
    custody_identity: Option<super::RouteIdentity>,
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
    custody_identity: Option<super::RouteIdentity>,
}

/// Test-only gate between a keyed call's durable admission and the frame
/// loop seeing its request (which, for a held shell call, files the
/// permission question). Lets a real-process test withdraw the call in that
/// window. With `AFT_TEST_LEDGER_ADMISSION_GATE` naming a path and a file at
/// that path, the admission writes `<path>.held` and waits, at most 60 s,
/// until the file is removed.
#[cfg(any(feature = "test-timing-hooks", feature = "test-hooks"))]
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
#[cfg(not(any(feature = "test-timing-hooks", feature = "test-hooks")))]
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
        /// A call under this key that still waits for its turn in its step.
        waiter: Option<super::step_order::LedgerCall>,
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
                waiter: None,
            })
        }
        _ => late_custody_request(op, arguments()).map(Custody::Late),
    }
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
            waiter,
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
                    waiter.as_ref().map(|call| ledger::WaitingCall {
                        digest: &call.digest,
                        scope: call.scope.as_ref(),
                    }),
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
                custody_identity: None,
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
                call_log: Default::default(),
                received: Default::default(),
                waiting: Default::default(),
                authorizing: Default::default(),
                ready,
                yield_admission_wait,
                kept_yields: Default::default(),
                attachers: Default::default(),
                #[cfg(test)]
                handoff_gate: TEST_ADMISSION_HANDOFF.try_with(Clone::clone).ok(),
                #[cfg(test)]
                attach_wait_without_poll: Default::default(),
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
        let Some(name) = body.get("name").and_then(Value::as_str) else {
            return;
        };
        if body
            .get("op")
            .is_some_and(|op| op.as_str() != Some("tool.call"))
            || recognized_operation(name)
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
                yieldable: super::call_yield::YieldableTool::of(name),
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
        self.log_received(&decoded, routes);
        self.defer_after_step(
            decoded,
            routes,
            executor,
            writer,
            metrics,
            Default::default(),
        )
    }

    pub(super) fn defer_after_step(
        self: &std::sync::Arc<Self>,
        decoded: super::DecodedFrame,
        routes: &std::collections::HashMap<super::RouteChannel, super::RouteIdentity>,
        executor: &std::sync::Arc<crate::context::Executor>,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
        mut prerequisites: LedgerPrerequisites<'_>,
    ) -> Result<(), super::DecodedFrame> {
        use super::*;
        use crate::db::call_ledger::{self as ledger, Admission, State};
        use persistence::timing;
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
        identity.normalize_tool_preset(&mut call.preset);
        if admit_host_catalog(&identity.harness, call.preset.as_deref(), &call.name).is_err() {
            return Err(decoded);
        }
        route_head_call_name(&mut call, identity.tool_scope_kind());
        let gate_checked = matches!(
            &prerequisites.step_resume,
            Some(step_order::Resume::Allowed)
        );
        let Some(call_key) = call.call_key.as_deref() else {
            return if gate_checked {
                Err(decoded)
            } else {
                metrics.step_order.admit_program_job(decoded, &identity)
            };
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
                identity.tool_scope_kind(),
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
            if !identity.consumer_elicitation_capable {
                return Err(decoded);
            };
            if call.name == "powershell" {
                plan_args
                    .as_object_mut()
                    .unwrap()
                    .insert("shell".into(), json!("powershell"));
            }
            if bash::prepare_untrusted_bash_plan(&plan_args, &identity.project_root).is_err() {
                return Err(decoded);
            };
        }
        // A person's host can ask about separate calls from one step at once.
        // The calls still take their normal executor lanes after permission.
        let ordered = !identity.personal_permissions()
            && (body.get("step").is_some()
                || metrics.step_order.holds_program_job(&decoded, &identity));
        if let Some((ctx, response)) = executor.actor_context(&identity.root).and_then(|ctx| {
            ctx.database_runtime_refusal("ledger-admission", "bash")
                .map(|response| (ctx, response))
        }) {
            let decoded = match prerequisites.defer_open(decoded, &ctx, &call.name, &response) {
                Ok(()) => return Ok(()),
                Err(frame) => frame,
            };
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
        let key = Self::key(&identity, call_key);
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
        let replay = match prerequisites.ready_step() {
            Some(step_order::Resume::Replay(result)) => Some(*result),
            _ => None,
        };
        let mut decoded = if !gate_checked && replay.is_none() && ordered {
            self.note_received(&decoded, routes);
            match self.check_step_key(
                decoded,
                &identity,
                candidate.clone(),
                executor,
                metrics,
                include_tool_result_body,
            ) {
                Ok(()) => return Ok(()),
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
                drained: false,
                stop_report: None,
                custody_identity: (identity.reply_custody() || identity.personal_permissions())
                    .then(|| identity.clone()),
            },
        );
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        decoded.phase_trace.begin_pre_dispatch_wait("call_ledger");
        let rx = if let Some(replay) = replay {
            // A probe that found a row already selected the replay under the
            // durable admission transaction. Do not retry it as a new call:
            // it skipped the step gate, and storage maintenance can have
            // removed the row since, so a retry would run it out of order.
            let _ = result_tx.send((
                replay.map(|admission| (admission, None)),
                Default::default(),
            ));
            None
        } else {
            let submitted = Instant::now();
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
                    let result = timing::measure_queued(submitted, || {
                        ledger_admission::run(
                            ctx,
                            &request_id,
                            candidate,
                            Some(state),
                            include_tool_result_body,
                        )
                        .map(|result| result.expect("fresh admission permits creating a row"))
                    });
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
            let (result, timing) = result_rx.await.unwrap_or_else(|_| {
                (
                    Err(response.expect("probe already sent its result")),
                    Default::default(),
                )
            });
            timing.record(
                &mut decoded.phase_trace,
                "call_ledger_worker",
                "call_ledger_db_slot",
                "call_ledger_db_lock",
            );
            decoded
                .phase_trace
                .note_pre_dispatch_stage("call_ledger_queue", timing.queue());
            match result {
                Ok((Admission::New, mut undispatched)) => {
                    let drained;
                    let admitted = {
                        let mut waiting = edge.waiting.lock().unwrap();
                        drained = admission_close::take_drained(&mut waiting, &decoded.frame);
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
                                    custody_identity: wait.custody_identity.clone(),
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
                        if let Some(drained) = drained {
                            drained.answer(undispatched, writer, metrics).await;
                        } else if let Some(new) = undispatched {
                            new.settle(
                                edge.call_log
                                    .take_disconnected(route, decoded.frame.header.corr),
                            );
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
                    let drained = {
                        let mut waiting = edge.waiting.lock().unwrap();
                        let drained = admission_close::take_drained(&mut waiting, &decoded.frame);
                        if let Some(wait) = waiting.get_mut(&(route, decoded.frame.header.corr)) {
                            wait.attached_repeat = true;
                        }
                        drained
                    };
                    if let Some(drained) = drained {
                        drained.answer(None, writer, metrics).await;
                        return;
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
                        let (frame, source, outcome) = match read {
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
                                let recheck = async {
                                    #[cfg(test)]
                                    if let Some(waiting) = edge.attach_wait_without_poll.get() {
                                        waiting.notify_one();
                                        return std::future::pending().await;
                                    }
                                    tokio::time::sleep(attach::ATTACH_RECHECK).await;
                                };
                                tokio::select! {
                                    _ = settled => {},
                                    _ = recheck => {},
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
                                (frame.map(|frame| (frame, false)), None, None)
                            }
                            attach::AttachRead::Settled(row) => (
                                edge.finish_recorded_result(
                                    &decoded.frame,
                                    &response_key,
                                    row.frame.as_ref(),
                                ),
                                row.tool_result_source,
                                row.outcome,
                            ),
                        };
                        if let Ok(frame) = frame {
                            let _ = send_reliable_writer_frame(
                                &writer,
                                &metrics,
                                attach::replay_frame(
                                    frame,
                                    (!carrier).then(|| {
                                        tool_dispatch::harness_display::replay_policy(
                                            &repeat_executor,
                                            &identity,
                                        )
                                    }),
                                    call.arguments.get("path").and_then(Value::as_str),
                                    source,
                                    outcome,
                                ),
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
                            attach::replay_frame(
                                frame,
                                (!carrier).then(|| {
                                    tool_dispatch::harness_display::replay_policy(
                                        &repeat_executor,
                                        &identity,
                                    )
                                }),
                                call.arguments.get("path").and_then(Value::as_str),
                                row.tool_result_source,
                                row.outcome,
                            ),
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
        let mut claims = Vec::new();
        if let Custody::Withdraw { key, waiter, .. } = &mut custody {
            if !self.has_live_key(key, None, &metrics.step_order) {
                claims = metrics
                    .step_order
                    .withdraw(key, &identity.root, stamp.as_ref());
                // A waiting call that this route may not withdraw stays in the
                // gate and still runs. The ledger job is told of it, so that it
                // refuses the withdrawal instead of answering `unknown_call`.
                *waiter = claims
                    .first()
                    .map(|claim| claim.call.clone())
                    .or_else(|| metrics.step_order.waiting_call(key, &identity.root));
            }
        }
        let effect = claims.first().map(|claim| claim.call.clone());
        // A retransmission of the withdrawal must queue behind the durable
        // claim, on the same ledger lane as a retransmission of the tool. Any
        // other withdrawal may kill a running task, which is no ledger work.
        // Runners poll for late results all the time. On the mutating lane one
        // poll behind a long read would stop every new read on the root. The
        // ledger lane also keeps an acknowledgement ahead of a later call that
        // uses the key it frees.
        let ledger_lane = match &custody {
            Custody::Withdraw { key, .. } => metrics.step_order.withdrawing(&identity.root, key),
            Custody::Late(_) => true,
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
        let mut completion = effect.as_ref().map(|call| {
            metrics
                .step_order
                .custody_completion(&custody_root, &call.key)
        });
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
                    if let Some(recorded) = effect {
                        for claim in claims {
                            // The new row stands for one call. A claim with other
                            // content or another epoch gets the row's refusal.
                            if new_step_record && claim.call == recorded {
                                let frame = step_order::not_started(
                                    &claim.request,
                                    &recorded.key,
                                    "withdrawn",
                                );
                                let _ = send_reliable_writer_frame(
                                    &writer,
                                    &metrics,
                                    frame,
                                    "withdrawn step call",
                                )
                                .await;
                            } else {
                                // Another call owns the row, or one won admission before
                                // the withdrawal transaction. Replay that row normally,
                                // including digest and scope checks.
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
                    let body =
                        match tool_dispatch::harness_display::replay_policy(&executor, &identity)
                            .project_custody_body(reply.body)
                        {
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

    /// Hands the call `key` back if it is waiting right now.
    #[allow(clippy::too_many_arguments)]
    fn try_yield(
        &self,
        identity: &super::RouteIdentity,
        metrics: &super::DispatchPathMetrics,
        route: super::RouteChannel,
        key: &crate::db::call_ledger::Key,
        reason: super::call_yield::YieldReason,
        received_during_admission: bool,
    ) -> TriedYield {
        use super::call_yield::{self, NotYieldable, YieldAnswer, YieldReason, YieldableTool};
        let restart = reason == YieldReason::RunnerRestart;
        let setting_refusal = reason.setting_refusal(identity);
        let mut handed_back = None;
        let mut held_watch = None;
        let answer = {
            let mut calls = self.calls.lock().unwrap();
            match calls.iter_mut().find(|((call_route, _), call)| {
                *call_route == route
                    && call.key == *key
                    && !call.detached
                    && call.withdrawn.is_none()
            }) {
                None if received_during_admission => {
                    // A call can still be queued for admission. Refuse the
                    // yield before it can be kept and retried on that call.
                    let refusal = setting_refusal.filter(|_| {
                        call_yield::route_refusal(identity).is_none()
                            && self.received.lock().unwrap().iter().any(|((r, _), call)| {
                                *r == route
                                    && call.key == *key
                                    && call.yieldable.is_some()
                                    && !*call.live.borrow()
                            })
                    });
                    YieldAnswer::NotYieldable(refusal.unwrap_or(NotYieldable::NotWaiting))
                }
                None => YieldAnswer::UnknownCall,
                // A restart-held call can only be released through the ledger.
                Some((_, call)) if call.yielded => YieldAnswer::UnknownCall,
                Some((&(_, corr), call)) => {
                    let refusal = if identity.call_yield && reason == YieldReason::Unsupported {
                        Some(NotYieldable::Reason)
                    } else if restart {
                        call_yield::restart_route_refusal(identity)
                    } else {
                        call_yield::route_refusal(identity)
                    };
                    let decision = if let Some(refusal) = refusal {
                        Err(refusal)
                    } else {
                        match call.yieldable {
                            None => Err(NotYieldable::Tool),
                            Some(_) if setting_refusal.is_some() => Err(NotYieldable::SettingOff),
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
        TriedYield {
            answer,
            handed_back,
            held_watch,
        }
    }

    /// Whether the call is still to be answered on this route: admitted, or
    /// received and on its way there.
    fn call_is_open(&self, route: super::RouteChannel, key: &crate::db::call_ledger::Key) -> bool {
        let admitted = self
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|((call_route, _), call)| {
                *call_route == route
                    && call.key == *key
                    && !call.detached
                    && !call.yielded
                    && call.withdrawn.is_none()
            });
        admitted
            || self
                .received
                .lock()
                .unwrap()
                .iter()
                .any(|((call_route, _), call)| *call_route == route && call.key == *key)
    }

    /// Tries a hand-back again until the call begins to wait, ends, or `until`
    /// has passed. A call can be there without waiting: behind an earlier call
    /// of the same step, or while its command starts.
    #[allow(clippy::too_many_arguments)]
    async fn yield_once_waiting(
        &self,
        identity: &super::RouteIdentity,
        metrics: &super::DispatchPathMetrics,
        route: super::RouteChannel,
        key: &crate::db::call_ledger::Key,
        reason: super::call_yield::YieldReason,
        mut tried: TriedYield,
        until: tokio::time::Instant,
    ) -> TriedYield {
        let started = tokio::time::Instant::now();
        while tried.not_waiting() && tokio::time::Instant::now() < until {
            // Asked before the next try, so that a call which is admitted in
            // between counts as open.
            if !self.call_is_open(route, key) {
                break;
            }
            let poll = if started.elapsed() < Duration::from_secs(5) {
                KEPT_YIELD_POLL
            } else {
                KEPT_YIELD_LATE_POLL
            };
            tokio::time::sleep(poll).await;
            tried = self.try_yield(identity, metrics, route, key, reason, true);
        }
        tried
    }

    /// Lets the call go as soon as it waits, although its yield has been
    /// answered `not_waiting`. The message or notice that asked for it still
    /// waits for this call: a runner can deliver it only after the step's last
    /// reply.
    fn keep_yield(
        self: &std::sync::Arc<Self>,
        identity: &super::RouteIdentity,
        writer: &super::WriterSender,
        metrics: &std::sync::Arc<super::DispatchPathMetrics>,
        route: super::RouteChannel,
        key: &crate::db::call_ledger::Key,
        reason: super::call_yield::YieldReason,
    ) {
        let kept = (route, key.clone());
        if !self.call_is_open(route, key) || !self.kept_yields.lock().unwrap().insert(kept.clone())
        {
            return;
        }
        let (edge, identity) = (self.clone(), identity.clone());
        let (writer, metrics) = (writer.clone(), metrics.clone());
        tokio::spawn(async move {
            let (route, key) = &kept;
            let until = tokio::time::Instant::now() + KEPT_YIELD_LIMIT;
            let tried = edge.try_yield(&identity, &metrics, *route, key, reason, true);
            let tried = edge
                .yield_once_waiting(&identity, &metrics, *route, key, reason, tried, until)
                .await;
            edge.kept_yields.lock().unwrap().remove(&kept);
            if tried.answer == super::call_yield::YieldAnswer::Accepted {
                tracing::info!(
                    route = %route, call_key = ?key.call_key,
                    "a call began to wait and was handed back"
                );
            }
            if let Some((corr, target)) = tried.handed_back {
                if let Err(error) = super::bash::answer_yielded_bash_call(
                    &writer, &identity, &metrics, *route, corr, target, false,
                )
                .await
                {
                    tracing::warn!(error = %error, "a handed-back bash call could not be answered");
                }
            }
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
        use super::call_yield::{NotYieldable, YieldAnswer, YieldReason};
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
        let reason = YieldReason::of(&yielded.reason);
        let restart = reason == YieldReason::RunnerRestart;
        let tried = self.try_yield(
            identity,
            metrics.as_ref(),
            route,
            &key,
            reason,
            received_during_admission,
        );
        let edge = self.clone();
        let identity = identity.clone();
        let executor = executor.clone();
        tokio::spawn(async move {
            let mut tried = tried;
            if reason.is_handoff() && tried.not_waiting() {
                let answer_by = tokio::time::Instant::now() + edge.yield_admission_wait;
                tried = edge
                    .yield_once_waiting(&identity, &metrics, route, &key, reason, tried, answer_by)
                    .await;
                if tried.not_waiting() {
                    edge.keep_yield(&identity, &writer, &metrics, route, &key, reason);
                }
            }
            let TriedYield {
                mut answer,
                handed_back,
                held_watch,
            } = tried;
            if answer == YieldAnswer::UnknownCall && identity.held_release && !restart {
                answer = super::held_release::try_release(
                    executor,
                    identity.clone(),
                    metrics.clone(),
                    key.clone(),
                    reason,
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
                    tracing::warn!(error = %error, "a handed-back bash call could not be answered");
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
            self.call_log.withdraw_settled(route, corr, reason);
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

    pub(super) fn custody_reply_identity(
        &self,
        request: (super::RouteChannel, u64),
    ) -> Option<super::RouteIdentity> {
        self.calls
            .lock()
            .unwrap()
            .get(&request)?
            .custody_identity
            .clone()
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
        if ask.personal.is_some() {
            return Err(decoded);
        }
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
        // The approval changes only the call's ledger row. The shell it allows
        // still takes the mutating lane when it launches.
        let rx = executor.submit_async(
            root,
            Lane::CallLedger,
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
        use crate::db::call_ledger::{self as ledger, RecordedFrame};
        use route_order::Reply;
        let (sender, mut receiver) = mpsc::channel::<WriterFrame>(WRITER_QUEUE_CAPACITY);
        let edge = self.clone();
        let order = route_order::RouteOrder::tracked();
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
                if outgoing.bash_drain_detach {
                    let call = {
                        let mut calls = edge.calls.lock().unwrap();
                        let correlation = (route, corr);
                        match calls.get(&correlation) {
                            Some(call) if call.detached => {
                                Some((call.root.clone(), call.key.clone(), true))
                            }
                            _ => calls
                                .remove(&correlation)
                                .map(|call| (call.root, call.key, false)),
                        }
                    };
                    if let Some((root, key, already_detached)) = call {
                        if !already_detached {
                            metrics.step_order.terminal_reply(route, corr);
                        }
                        // The shell still owns the durable result. For a call
                        // that already got a held reply, its task write must
                        // still settle the ledger, but no frame goes out again.
                        // A call that is answered here is told that a notice
                        // follows, so that is saved before the reply leaves.
                        let notice_session = outgoing
                            .bash_drain_notice_session
                            .take()
                            .filter(|_| !already_detached);
                        let ticket = order.reserve(route);
                        let rx = executor.submit_async(
                            root,
                            Lane::Mutating,
                            "ledger-detach".into(),
                            Box::new(move |ctx| {
                                let (saved, task) =
                                    detach_shell_row(ctx, &key, notice_session.as_deref());
                                Response::success(
                                    "ledger-detach",
                                    json!({"saved": saved, "task": task}),
                                )
                            }),
                        );
                        let receipt = edge.call_log.take(route, corr);
                        let (actual, order) = (actual.clone(), order.clone());
                        tokio::spawn(async move {
                            let detached =
                                await_executor_response(rx, "ledger-detach".into()).await;
                            let saved = detached.data["saved"] == true;
                            let answer = receipt.map(|receipt| {
                                receipt.answer("held", detached.data["task"].as_str())
                            });
                            let reply = if already_detached {
                                if let Some(answer) = answer.filter(|_| saved) {
                                    answer.log();
                                }
                                None
                            } else {
                                Some(Reply::new(outgoing, answer, saved))
                            };
                            order.complete(ticket, reply, &actual).await;
                        });
                        continue;
                    }
                }
                // Each body is parsed at most once, and only when needed.
                let mut parsed = None;
                let hold = held_mark(&outgoing, &mut parsed);
                let handoff = hold.as_ref().is_some_and(|hold| hold.reason == "running");
                // Producers send marked running holds only after saving them.
                let saved_handoff = handoff && outgoing.held_mark.is_some();
                let receipt = if terminal && (hold.is_none() || handoff) {
                    edge.call_log.take(route, corr)
                } else {
                    None
                };
                if terminal && hold.is_none() && !outgoing.held_reply {
                    metrics.step_order.reply(route, corr, outgoing.header.ty);
                } else if terminal {
                    metrics.step_order.held(route, corr);
                }
                let call = match &hold {
                    Some(hold) => {
                        outgoing.held_reply = true;
                        let mut calls = edge.calls.lock().unwrap();
                        if let Some(call) = calls.get(&(route, corr)) {
                            publish_call_display(
                                outgoing.bash_display_handoff.take(),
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
                    let answer = receipt.map(|receipt| {
                        let body = proxy_body(&mut parsed, &outgoing.body);
                        if handoff {
                            receipt.answer("held", body["held"]["detail"]["task_id"].as_str())
                        } else {
                            receipt.answer(
                                call_log::frame_outcome(
                                    outgoing.header.ty,
                                    body,
                                    outgoing.native_error_code.as_deref(),
                                ),
                                None,
                            )
                        }
                    });
                    // A route's Goodbye, and frames after it, may wait behind
                    // the route's terminals that are still settling.
                    let durable = saved_handoff || outgoing.retained_call_replay;
                    let Some(reply) = order.admit(route, Reply::new(outgoing, answer, durable))
                    else {
                        continue;
                    };
                    if !reply.send(&actual).await {
                        break;
                    }
                    continue;
                };
                // The withdrawal or scope end already settled the ledger.
                // A hold answered this correlation, so its completion only
                // releases the in-memory attachment.
                if call.shell
                    && call.detached
                    && ledger_settlement::durably_withdrawn(&call).is_some()
                {
                    continue;
                }
                let display_result = proxy_body(&mut parsed, &outgoing.body);
                publish_call_display(
                    outgoing.bash_display_handoff.take(),
                    &call.key,
                    false,
                    outgoing.header.ty == FrameType::Error || display_result["isError"] == true,
                    display_result["code"]
                        .as_str()
                        .or_else(|| display_result["errorCode"].as_str()),
                );
                let refusal = display_result["code"]
                    .as_str()
                    .or_else(|| display_result["errorCode"].as_str())
                    .or(outgoing.native_error_code.as_deref());
                // The caller gets this reply, so it can act on "retry the call".
                let told_to_retry = refusal == Some(drain::MODULE_DRAINING_ERROR_CODE)
                    && !call.detached
                    && !call
                        .custody_identity
                        .as_ref()
                        .is_some_and(RouteIdentity::custody_route_closed);
                let actual = actual.clone();
                let detached = call.detached;
                let withdrawn = call.withdrawn == Some("withdrawn");
                // Save the complete tool-result data before projecting the
                // outgoing frame for a detached held call's terminal body.
                let (mut tool_body_for_job, projection_error) =
                    match outgoing.tool_result_source_for_retention() {
                        Ok(body) => (body, None),
                        Err(error) => (None, Some(error.to_string())),
                    };
                let mut record_for_job = None;
                if detached {
                    outgoing.discard_script_result();
                    if let Err(error) = outgoing.project_tool_result() {
                        // Nothing is sent: the request was already answered.
                        // The row still settles, or its late result is never
                        // published and the call later reads as unknown.
                        log::warn!("held terminal projection failed: {error}");
                        record_for_job = Some(ledger::unknown_held_result());
                        tool_body_for_job = None;
                    }
                }
                let record_for_job = record_for_job.unwrap_or_else(|| {
                    let mut body = copy_terminal_body(&outgoing.body);
                    outgoing.append_retained_display(&mut body);
                    RecordedFrame {
                        ty: outgoing.header.ty,
                        body,
                    }
                });
                // A detached call's request was already answered, so it has
                // no frame for the route to wait for.
                let ticket = (!detached).then(|| order.reserve(route));
                let order = order.clone();
                // The reply is held until this settlement commits. On the
                // call-ledger lane it does not wait for the root's reads,
                // maintenance or a running writer.
                let detach_ready = call.detach_ready.take();
                let custody = call.custody_identity.take();
                let executor = executor.clone();
                let submit = move || {
                    executor.submit_async(
                        call.root.clone(),
                        Lane::CallLedger,
                        "ledger-settle".into(),
                        Box::new(move |ctx| {
                            ledger_settlement::run(
                                ctx,
                                &call,
                                detached,
                                told_to_retry,
                                record_for_job,
                                tool_body_for_job,
                                projection_error,
                            )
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
                    let live = ticket.is_some()
                        && !custody
                            .as_ref()
                            .is_some_and(RouteIdentity::custody_route_closed);
                    let reply = Reply::settled(outgoing, receipt, settled, withdrawn, live);
                    if let Some(ticket) = ticket {
                        order.complete(ticket, reply, &actual).await;
                    }
                });
            }
        });
        (sender, task)
    }
}

fn publish_call_display(
    handoff: Option<super::bash::DisplayHandoff>,
    key: &crate::db::call_ledger::Key,
    held: bool,
    error: bool,
    reason: Option<&str>,
) {
    if let Some(handoff) = handoff {
        handoff.publish(key.clone(), held, error, reason.map(str::to_owned));
    } else {
        super::rich_ui::display::reply(key, held, error, reason);
    }
}

/// Leave the call's result to its task. `notice_session` is the session whose
/// reply promises a completion notice: the command then becomes a background
/// task here, because AFT may stop as soon as the reply is out, and a task
/// saved as foreground owes nobody a notice after the restart.
fn detach_shell_row(
    ctx: &crate::context::AppContext,
    key: &crate::db::call_ledger::Key,
    notice_session: Option<&str>,
) -> (bool, Option<String>) {
    let (saved, task) = ctx.db().and_then(|db| {
        let conn = db.lock().ok()?;
        // recovered=1 makes terminal task writes record the call's result
        // instead of waiting for an attached reply. A detach needs that same
        // behavior as restart recovery, since the command keeps running.
        let saved = match conn.execute("UPDATE call_ledger SET recovered=1 WHERE carrier=?1 AND call_key=?2 AND state='DispatchStarted'", rusqlite::params![key.carrier, key.call_key]) {
            Ok(rows) => rows > 0,
            Err(error) => {
                log::warn!("call ledger detach failed: {error}");
                return None;
            }
        };
        let task = crate::db::call_ledger::get(&conn, key).ok().flatten().and_then(|row| row.task_id);
        Some((saved, task))
    }).unwrap_or_default();
    if let Some(task) = task.as_deref() {
        if let Some(session) = notice_session.filter(|_| saved) {
            if let Err(error) = ctx.bash_background().promote(task, session) {
                log::warn!("completion notice of detached task {task} was not saved: {error}");
            }
        }
        ctx.bash_background()
            .capture_display_reply(&json!({"task_id":task,"status":"running"}));
        super::rich_ui::display::reply(key, true, false, Some("running"));
        ctx.bash_background().settle_detached_call(task);
    }
    (saved, task)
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
fn legacy_file_path_digests(name: &str) -> &'static [String] {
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

fn unserved_argument(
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
fn admit_as(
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
    let settled = clear_meaning::settled(call, &call.name)?;
    let (call, ignored) = settled
        .as_ref()
        .map_or((call, &[][..]), |(call, ignored)| (call, &ignored[..]));
    admit_arguments_for(call, role, true, hashline_route, ignored)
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
            .any(|(tool, _)| *tool == name)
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
    admit_arguments_for(call, role, check_pin, false, &[])
}

/// [`admit_arguments`] for a route whose head catalog may have served the
/// hashline `edit` when `hashline_route`. Which arm it served is recorded in
/// aft.db (see [`record_runner_head_edit_mode`]), which admission runs too
/// early to read, so a head's `edit` call is checked against the arm it
/// takes: the hashline arm for a call pinned to that arm, or an unpinned call
/// with a `patch`, and the standard arm otherwise. The call is decoded with
/// the recorded grammar when it runs (see `run_tool_call::prepare_tool_call`),
/// which refuses the other arm.
///
/// `ignored` names the arguments that were already taken out of `call`.
fn admit_arguments_for(
    call: &cortexkit_role_tool_provider::call::ToolCallRequest,
    role: CallerRole,
    check_pin: bool,
    hashline_route: bool,
    ignored: &[String],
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
    // A bash call is checked against the maximal schema. The process opt-in
    // gate runs before admission, and the frozen local-secret choice and remote
    // policy are checked again off-loop before dispatch. A
    // read, outline or zoom call is checked against the schema with `ref` the
    // same way; the command refuses `ref` while `revision_reads` is off.
    let tool = served.maximal();
    if let Some(encoded) = call.schema_pin.as_ref().filter(|_| check_pin) {
        versions::admit_pin(call, encoded, role, served, hashline_edit)?;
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
    if let Some(refusal) =
        clear_meaning::missing_beside_unknown(&call.name, ignored, arguments, &tool.input_schema)
    {
        return Err(refusal);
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
/// A named catalog preset wins. Without one, a scoped route uses the role
/// declared by its scope, and an unscoped legacy route can use the AFT plugin's
/// `worker_session` flag. Tool arguments never decide the role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CallerRole {
    #[default]
    Head,
    Worker,
    Reader,
}

impl CallerRole {
    pub(super) fn preset(self) -> CatalogPreset {
        match self {
            Self::Head => CatalogPreset::Head,
            Self::Worker => CatalogPreset::Worker,
            Self::Reader => CatalogPreset::Reader,
        }
    }

    pub(crate) fn from_preset(preset: CatalogPreset) -> Self {
        match preset {
            CatalogPreset::Head => Self::Head,
            CatalogPreset::Worker => Self::Worker,
            CatalogPreset::Reader => Self::Reader,
        }
    }

    /// Whether the core treats the caller as a delegated worker.
    pub(crate) fn is_worker(self) -> bool {
        self == Self::Worker
    }

    /// Whether the tools this caller has include `bash_watch`. A worker
    /// preset includes it; a presetless legacy plugin worker has its own watch
    /// tool, while a presetless v1 call is resolved as `Head`.
    pub(crate) fn has_bash_watch(self) -> bool {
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
/// before presets existed. A scoped route takes its scope's kind instead (see
/// [`resolve_caller_role`]).
pub(crate) const UNSCOPED_DEFAULT_PRESET: CatalogPreset = CatalogPreset::Head;

/// Runner catalogs use bare names. A presetless plugin call retains its
/// registered names even when it is a plugin subagent's call.
pub(super) fn reply_tool_names(
    role: RouteRole,
    uses_catalog: bool,
) -> crate::host_tool_names::ReplyToolNames {
    use crate::host_tool_names::ReplyToolNames;

    if role == RouteRole::ToolProviderV1 || uses_catalog {
        ReplyToolNames::Bare
    } else {
        ReplyToolNames::Plugin
    }
}

/// The one place a tool call's preset becomes the role it runs under.
///
/// `preset` is the call's `ToolCallRequest.preset` (subc-protocol 0.29), the
/// same preset the runner fetched its catalog with. A known preset applies,
/// and an unknown one is refused by name.
///
/// `route_scope` is the kind of the scope the daemon stamped on the route, or
/// `None` for an unscoped route. A call that names no preset on a `head` or
/// `worker` scope runs as that kind: its owner declared the role when it
/// registered the scope, so the call has nothing to add. The MCP gateway
/// (`subc-mcp`) is such an owner: it registers each host session as a `head`
/// scope and, inventing no identity for the host, sends no preset. Any other
/// scope kind has no preset of its own, so the call must name one. On an
/// unscoped route a call that names none gets the AFT plugins'
/// `worker_session` role when it carries that flag, and
/// [`UNSCOPED_DEFAULT_PRESET`] otherwise.
pub(super) fn resolve_caller_role(
    preset: Option<&str>,
    route_scope: Option<ScopeKind>,
    plugin_worker_flag: bool,
) -> Result<CallerRole, ErrorBody> {
    resolve_role(
        preset,
        route_scope,
        RoleRequest::Call { plugin_worker_flag },
    )
}

enum RoleRequest {
    Call { plugin_worker_flag: bool },
    Discovery { worker_program: bool },
}

pub(super) fn resolve_discovery_role(
    route_scope: Option<ScopeKind>,
    worker_program: bool,
) -> CallerRole {
    resolve_role(None, route_scope, RoleRequest::Discovery { worker_program })
        .expect("a catalog discovery request has a default role")
}

fn resolve_role(
    preset: Option<&str>,
    route_scope: Option<ScopeKind>,
    request: RoleRequest,
) -> Result<CallerRole, ErrorBody> {
    match (preset, route_scope) {
        (Some(name), _) => {
            CatalogPreset::parse("preset", Some(name)).map(CallerRole::from_preset)
        }
        (None, Some(ScopeKind::Head)) => Ok(CallerRole::Head),
        (None, Some(ScopeKind::Worker)) => Ok(CallerRole::Worker),
        (None, scope) => match request {
            // Programs discover their tools without a preset on a run scope,
            // then name a preset on their calls. Other discovery routes keep
            // their historical head default even if calls must name a preset.
            RoleRequest::Discovery { worker_program } => Ok(if worker_program {
                CallerRole::Worker
            } else {
                CallerRole::from_preset(UNSCOPED_DEFAULT_PRESET)
            }),
            RoleRequest::Call { .. } if scope.is_some() => Err(errors::invalid_request(
                "preset",
                "a tool call on a route bound under a scope must name its catalog preset (\"head\", \"worker\" or \"reader\")",
            )),
            RoleRequest::Call { plugin_worker_flag } => Ok(if plugin_worker_flag {
                CallerRole::Worker
            } else {
                CallerRole::from_preset(UNSCOPED_DEFAULT_PRESET)
            }),
        },
    }
}

/// The bare tool a head's call reaches when it uses a name from an older
/// catalog. `None` for current names and unrecognized aliases.
fn head_catalog_name(name: &str) -> Option<&'static str> {
    METADATA
        .iter()
        .map(|(bare, _)| *bare)
        .find(|bare| legacy_head_tool_alias(bare) == Some(name))
}

/// Normalize a runner's tool name before admission, recording and dispatch.
/// Heads may still use the old plugin-style names; any preset may send the
/// old patch spelling. A matching schema pin is renamed with it.
pub(super) fn route_head_call_name(
    call: &mut cortexkit_role_tool_provider::call::ToolCallRequest,
    route_scope: Option<ScopeKind>,
) -> Option<String> {
    let catalog_name = if call.name == "apply_patch" {
        "patch"
    } else if matches!(
        resolve_caller_role(call.preset.as_deref(), route_scope, false),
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_modes_match_exact_tool_table_and_keep_all_classic_tools() {
        use cortexkit_role_tool_provider::{
            catalog::{check_modes, serves_call_mode},
            CallMode,
        };
        let table = [
            ("bash", false),
            ("powershell", false),
            ("read", true),
            ("write", false),
            ("edit", false),
            ("patch", false),
            ("grep", true),
            ("glob", true),
            ("search", true),
            ("outline", true),
            ("zoom", true),
            ("inspect", false),
            ("callgraph", true),
            ("conflicts", false),
            ("ast_search", false),
            ("ast_replace", false),
            ("delete", false),
            ("move", false),
            ("safety", false),
            ("bash_status", false),
            ("bash_kill", false),
            ("bash_write", false),
        ];
        let head = tools(&[], true);
        assert_eq!(head.len(), table.len());
        for (name, flow) in table {
            let tool = head.iter().find(|tool| tool.name == name).unwrap();
            let expected = if flow {
                vec![CallMode::Classic, CallMode::Codemode, CallMode::Flow]
            } else {
                vec![CallMode::Classic, CallMode::Codemode]
            };
            assert_eq!(tool.modes.as_ref(), Some(&expected), "{name}");
            check_modes(tool).unwrap();
            assert!(serves_call_mode(tool, &CallMode::Classic), "{name}");
            assert!(
                !serves_call_mode(tool, &CallMode::Unknown("future".into())),
                "{name}"
            );
        }
        for preset in [CatalogPreset::Worker, CatalogPreset::Reader] {
            for tool in tools_for_session(preset, &[], true, false, false) {
                check_modes(&tool).unwrap();
                assert!(serves_call_mode(&tool, &CallMode::Classic));
                if tool.name == "bash_watch" {
                    // The head list above has no `bash_watch` to compare with.
                    assert_eq!(
                        tool.modes,
                        Some(vec![CallMode::Classic, CallMode::Codemode])
                    );
                } else {
                    assert_eq!(
                        tool.modes,
                        head.iter()
                            .find(|head| head.name == tool.name)
                            .unwrap()
                            .modes
                    );
                }
            }
        }
    }

    #[test]
    fn ledger_scope_owner_and_route_principal_have_identical_canonical_bytes() {
        for principal in [
            subc_protocol::Principal::Direct,
            subc_protocol::Principal::Reserved {
                module_id: "agent".into(),
            },
            subc_protocol::Principal::Unverified,
        ] {
            let stamp = subc_protocol::scope::ScopeStamp::new(
                principal.clone(),
                "scope",
                7,
                subc_protocol::scope::ScopeKind::Head,
            )
            .with_owner_authorized(true);
            assert_eq!(
                ledger_scope(&stamp).owner.as_bytes(),
                super::super::principal_id(&Some(principal))
                    .unwrap()
                    .as_bytes()
            );
        }
    }
    use cortexkit_role_tool_provider::catalog::{check_flat_schema, structural_schema};
    use std::collections::BTreeSet;

    /// [`admit`] for a call on an unscoped route that names no preset.
    fn admit_plain(
        call: &cortexkit_role_tool_provider::call::ToolCallRequest,
        disabled: &[String],
        powershell_available: bool,
        session: &str,
        trusted: bool,
    ) -> Result<CallerRole, ErrorBody> {
        admit(call, None, disabled, powershell_available, session, trusted)
    }

    fn call(name: &str, arguments: Value) -> cortexkit_role_tool_provider::call::ToolCallRequest {
        serde_json::from_value(json!({"name": name, "arguments": arguments})).unwrap()
    }

    #[test]
    fn tool_views_table_covers_all_current_schema_variants() {
        for preset in [CatalogPreset::Head, CatalogPreset::Worker] {
            for (base, remote, revision, _) in build_tools(preset) {
                for tool in std::iter::once(base).chain(remote).chain(revision) {
                    if !matches!(tool.name.as_str(), "bash" | "edit" | "write" | "patch") {
                        continue;
                    }
                    let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
                        .encode()
                        .unwrap();
                    assert!(
                        super::super::tool_views::view(&pin).is_some(),
                        "missing current view {pin}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_personal_catalog_names_the_basic_tool_that_each_tool_replaces() {
        let render = |personal| {
            let (request, preset) = validate_catalog_request(preset_request("head")).unwrap();
            catalog_for_route_with_override(
                request,
                preset,
                &[],
                false,
                (false, false),
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                (false, false, personal, "opencode2"),
                HeadSettings::from_config(&crate::config::Config::default()),
                None,
            )
            .unwrap()
            .answer
        };
        let managed = render(false);
        assert!(!managed.to_string().contains("stands_in"));
        let mut personal = render(true);
        assert_ne!(personal["catalog_digest"], managed["catalog_digest"]);
        let mut named = BTreeSet::new();
        for tool in personal["tools"].as_array_mut().unwrap() {
            let name = tool["name"].as_str().unwrap().to_owned();
            tool["capabilities"].as_array_mut().unwrap().retain(|tag| {
                let tag = tag.as_str().unwrap();
                let basic = tag.strip_prefix("aft:stands_in.");
                if let Some(basic) = basic {
                    named.insert(format!("{name}={basic}"));
                }
                basic.is_none()
            });
        }
        let named: Vec<_> = named.iter().map(String::as_str).collect();
        assert!(named.contains(&"bash=shell/v1"), "{named:?}");
        for basic in ["read", "write", "edit", "patch", "grep", "glob"] {
            let pair = format!("{basic}={basic}/v1");
            assert!(named.contains(&pair.as_str()), "{named:?}");
        }
        assert_eq!(named.len(), 7, "{named:?}");
        let managed = managed["tools"].as_array().unwrap();
        let personal = personal["tools"].as_array().unwrap();
        assert_eq!(personal.len(), managed.len());
        for (person, managed) in personal.iter().zip(managed) {
            assert_eq!(person["name"], managed["name"]);
            let properties = person["input_schema"]["properties"].as_object().unwrap();
            assert!(properties
                .keys()
                .all(|key| !super::super::personal_permissions::unoffered_argument(key)));
            for (key, value) in managed["input_schema"]["properties"].as_object().unwrap() {
                if !super::super::personal_permissions::unoffered_argument(key) {
                    assert_eq!(properties.get(key), Some(value), "{key}");
                }
            }
        }
    }

    #[test]
    fn worker_awaited_work_catalog_changes_only_bash_text_and_leaves_views_pinned() {
        for (runon, local_secrets) in [(false, false), (true, false), (false, true), (true, true)] {
            let render = |awaited_work| {
                let (request, preset) = validate_catalog_request(preset_request("worker")).unwrap();
                render_catalog(
                    request,
                    preset,
                    &[],
                    false,
                    (runon, false),
                    crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                    RenderOptions {
                        confined: false,
                        rich_ui: false,
                        personal: false,
                        custody: false,
                        awaited_work,
                        host_tools: None,
                        head: HeadSettings {
                            local_secrets,
                            ..HeadSettings::from_config(&crate::config::Config::default())
                        },
                    },
                    None,
                )
                .unwrap()
                .answer
            };
            let old = render(false);
            let mut active = render(true);
            let old_text = description(&old, "bash");
            let expected = old_text
                .replace("One that runs long moves to the background as a task that never wakes you.", "One that runs long moves to the background, and its result reaches you when it ends, even after you end your turn.")
                .replace(", then wait on it with bash_watch before you report; never poll bash_status in a loop", "; never poll bash_status in a loop");
            assert_ne!(expected, old_text);
            assert_eq!(description(&active, "bash"), expected);
            for catalog in [&old, &active] {
                let bash = catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["name"] == "bash")
                    .unwrap();
                let tool: CatalogTool = serde_json::from_value(bash.clone()).unwrap();
                let pin = tool.schema_pin().encode().unwrap();
                let answer = super::super::tool_views::answer(json!({"pins":[pin]})).unwrap();
                let view: cortexkit_role_tool_provider::views::ViewManifest =
                    serde_json::from_value(answer["views"][&pin].clone()).unwrap();
                assert!(view.check_pin(&pin).unwrap());
            }
            for field in ["generation", "catalog_digest"] {
                active[field] = old[field].clone();
            }
            active["tools"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["name"] == "bash")
                .unwrap()["description"] = json!(old_text);
            assert_eq!(active, old, "runon={runon} local_secrets={local_secrets}");
        }
    }

    #[test]
    fn warm_admission_does_not_rebuild_catalog_or_validator() {
        let request = call("read", json!({"filePath": "src/main.rs", "limit": 200}));
        admit(&request, None, &[], true, "session", true).unwrap();
        let compiled = VALIDATORS_COMPILED.load(std::sync::atomic::Ordering::SeqCst);
        ADMISSION_WORK.with(|count| count.set((0, 0)));
        for _ in 0..12 {
            admit(&request, None, &[], true, "session", true).unwrap();
        }
        let work = ADMISSION_WORK.with(std::cell::Cell::get);
        assert_eq!(
            work,
            (0, 0),
            "catalog builds, validator compilations: {work:?}"
        );
        assert_eq!(
            VALIDATORS_COMPILED.load(std::sync::atomic::Ordering::SeqCst),
            compiled,
            "warm admission must not compile on another thread either"
        );
    }

    #[test]
    fn admission_requires_session() {
        let error =
            admit_plain(&call("grep", json!({"pattern":"x"})), &[], true, "", true).unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(error.detail.unwrap()["field"], "session");
    }

    #[test]
    fn admission_refuses_unknown_arguments_of_a_tool_that_changes_files() {
        let error = admit_plain(
            &call(
                "write",
                json!({"path":"a.txt", "content":"x", "not_served": true}),
            ),
            &[],
            true,
            "session",
            true,
        )
        .unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(error.detail.unwrap()["field"], "not_served");
    }

    #[test]
    fn schema_argument_refusal_names_key_and_offers_served_spellings() {
        for (tool, arguments, field, message) in [
            // With `extend_timeout` the status call moves a command's limit.
            (
                "bash_status",
                json!({"compressed":false, "extend_timeout":1000, "taskId":"bash-dcad1ef2841853fa"}),
                "compressed",
                "Argument \"compressed\" is not in the served schema. Served arguments: extend_timeout, outputMode, outputOffset, stderrOffset, taskId.",
            ),
            // Without its pattern the call can't run, so the unknown argument
            // isn't ignored.
            (
                "grep",
                json!({"query":"x"}),
                "query",
                "Argument \"query\" is not in the served schema. Served arguments: include, offset, path, pattern.",
            ),
            // Dropping a misspelled `path` would search the whole project.
            (
                "grep",
                json!({"pattern":"x", " path":"src"}),
                " path",
                "Argument \" path\" is not in the served schema. Served arguments: include, offset, path, pattern.",
            ),
        ] {
            let error =
                admit_plain(&call(tool, arguments), &[], true, "session", true).unwrap_err();
            assert_eq!(error.code, errors::INVALID_REQUEST);
            assert_eq!(error.message, message);
            assert_eq!(error.detail, Some(json!({"field":field})));
        }
    }

    #[test]
    fn reading_calls_are_admitted_with_unknown_and_sister_arguments() {
        for (tool, sent, runs, ignored) in [
            (
                "grep",
                json!({"pattern":"x", "limit":5, "raw_text":true}),
                json!({"pattern":"x"}),
                &["limit", "raw_text"][..],
            ),
            (
                "outline",
                json!({"path":"src"}),
                json!({"target":"src"}),
                &[],
            ),
            (
                "search",
                json!({"query":"x", "limit":5, "include":"*.rs"}),
                json!({"query":"x", "topK":5}),
                &["include"],
            ),
            (
                "bash_status",
                json!({"taskId":"bash-c1dd0f5b95c50e46", "stdoutOffset":0, "extend_timeout":1000}),
                json!({"taskId":"bash-c1dd0f5b95c50e46", "outputOffset":0, "extend_timeout":1000}),
                &[],
            ),
        ] {
            admit_plain(&call(tool, sent.clone()), &[], true, "session", true).unwrap();
            let mut settled = sent;
            let names = settle_arguments(tool, &mut settled).unwrap();
            assert_eq!(
                (settled, &names[..]),
                (
                    runs,
                    &ignored
                        .iter()
                        .map(|name| name.to_string())
                        .collect::<Vec<_>>()[..]
                )
            );
        }
        let both = call("search", json!({"query":"x", "limit":5, "topK":6}));
        let refused = admit_plain(&both, &[], true, "session", true).unwrap_err();
        assert_eq!(refused.code, errors::INVALID_REQUEST);
    }

    /// The commands' own lists decide on routes without admission, so an
    /// argument missing there would be dropped from a plugin's or MCP's call.
    #[test]
    fn every_served_argument_of_a_reading_tool_is_one_its_command_takes() {
        use crate::subc_translate::clear_meaning::{call_only_reads, command_takes};
        let mut reading = Vec::new();
        for tool in versions::current_pin_tools() {
            if !call_only_reads(&tool.name, &json!({})) {
                continue;
            }
            reading.push(tool.name.as_str());
            for argument in tool.input_schema["properties"].as_object().unwrap().keys() {
                assert!(
                    command_takes(&tool.name, argument),
                    "{}: {argument}",
                    tool.name
                );
            }
        }
        for tool in READER_TOOLS {
            assert!(reading.contains(tool), "{tool}");
        }
    }

    #[test]
    fn local_secret_catalogs_compose_without_changing_off_bytes() {
        const APPROVED: &str = "Commands that ask for a password or key (sudo, ssh, git over HTTPS) get it only after the user approves each use on their phone or desktop. The secret never enters the shell or its output. Put sudo as a plain word at the start of the command, with literal arguments; the shell cannot build a sudo command from variables or substitutions.";
        for preset in [CatalogPreset::Head, CatalogPreset::Worker] {
            for runon in [false, true] {
                for revision_reads in [false, true] {
                    let off = tools_for_session(preset, &[], true, runon, revision_reads);
                    assert_eq!(
                        serde_json::to_vec(&off).unwrap(),
                        serde_json::to_vec(&tools_for_session_with_local_secrets(
                            preset,
                            &[],
                            true,
                            runon,
                            revision_reads,
                            false
                        ))
                        .unwrap()
                    );
                    let on = tools_for_session_with_local_secrets(
                        preset,
                        &[],
                        true,
                        runon,
                        revision_reads,
                        true,
                    );
                    for (off, on) in off.iter().zip(&on) {
                        if off.name != "bash" {
                            assert_eq!(
                                serde_json::to_vec(off).unwrap(),
                                serde_json::to_vec(on).unwrap()
                            );
                            continue;
                        }
                        assert!(off.input_schema["properties"].get("sudo").is_none());
                        assert_eq!(
                            on.input_schema["properties"]["sudo"]["required"],
                            json!(["purpose", "expects", "undoable"])
                        );
                        assert_eq!(on.input_schema["properties"].get("runon").is_some(), runon);
                        assert_eq!(
                            on.description.as_ref().unwrap().matches(APPROVED).count(),
                            1
                        );
                        assert!(!off.description.as_ref().unwrap().contains(APPROVED));
                        let mut stripped = on.input_schema.clone();
                        stripped["properties"]
                            .as_object_mut()
                            .unwrap()
                            .remove("sudo");
                        assert_eq!(stripped, off.input_schema);
                    }
                }
            }
        }
    }

    #[test]
    fn schema_argument_refusal_bounds_and_quotes_malformed_keys() {
        let key = format!("bad\n{}", "🍏".repeat(1_000));
        let error = unserved_argument("read", &key, &serde_json::Map::new());
        assert_eq!(error.detail, Some(json!({"field":key})));
        assert_eq!(error.message.lines().count(), 1);
        assert_eq!(
            error.message,
            format!(
                "Argument \"bad\\n{}\"… is not in the served schema.",
                "🍏".repeat(76)
            )
        );
    }

    #[test]
    fn admission_disables_companions_regardless_of_task_spelling() {
        for name in ["bash_status", "bash_kill", "bash_write"] {
            for arguments in [
                json!({"task_id":"x"}),
                json!({"taskId":"x"}),
                json!({"task_id":"x", "taskId":"x"}),
            ] {
                let error = admit_plain(
                    &call(name, arguments),
                    &[name.into()],
                    true,
                    "session",
                    true,
                )
                .unwrap_err();
                assert_eq!(error.code, errors::TOOL_DISABLED, "{name}");
            }
        }
    }

    #[test]
    fn admission_refuses_malformed_schema_pin() {
        let mut request = call("grep", json!({"pattern":"x"}));
        request.schema_pin = Some("malformed".into());
        let error = admit_plain(&request, &[], true, "session", true).unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(error.detail.unwrap()["field"], "schema_pin");
    }

    /// `role.describe` serves exactly the declaration pinned in the
    /// conformance fixture: `role.describe`, `tool.catalog` and `tool.call`
    /// plus `tool.withdraw`, `tool.yield`, `tool.stop_session`, `late_results` and `late_results.ack`,
    /// and the root-confinement capability used for worker admission.
    #[test]
    fn slice_b_declaration_matches_independent_fixture_without_normalizing_other_fields() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_provider_conformance.json"
        ))
        .unwrap();
        let mut actual = describe();
        assert_eq!(actual["implementation_version"], env!("CARGO_PKG_VERSION"));
        actual["implementation_version"] = json!("<built-package-version>");
        assert_eq!(actual, fixtures["slice_b"]["declaration"]);
    }

    #[test]
    fn every_served_capability_tag_is_defined_or_aft_namespaced() {
        // The commons checker accepts the role's defined unprefixed tags and
        // syntactically valid `<namespace>:<name>/v<N>` tags; AFT's own tags
        // must sit in the `aft` namespace.
        for (name, tag) in METADATA {
            if tag.is_empty() {
                continue;
            }
            cortexkit_role_tool_provider::check_capability_tag(tag)
                .unwrap_or_else(|problem| panic!("{name} carries {tag:?}: {problem}"));
            if tag.contains(':') {
                assert!(tag.starts_with("aft:"), "{name} carries foreign {tag:?}");
            } else {
                assert!(
                    cortexkit_role_tool_provider::DEFINED_CAPABILITY_TAGS.contains(tag),
                    "{name} carries undefined {tag:?}"
                );
            }
        }
    }

    #[test]
    fn system_text_names_exactly_the_tools_served_beside_it() {
        let broca = json!({"system_text": {"preset": "broca", "params": {"worker": true}}});
        let reader = json!({
            "preset": "reader",
            "params": {"tools": ["glob", "grep", "read", "search"]},
            "system_text": {"preset": "reader"},
        });
        for (request, disabled, available) in [
            (broca.clone(), vec![], false),
            (broca.clone(), vec![], true),
            (broca, vec!["aft_outline".to_string()], true),
            (reader, vec![], true),
        ] {
            let reply = catalog(request.clone(), &disabled, available).unwrap();
            let mut served: Vec<String> = reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string())
                .collect();
            served.sort();
            served.dedup();
            let named: Vec<String> =
                serde_json::from_value(reply["system_text"]["tool_names"].clone()).unwrap();
            assert_eq!(
                named, served,
                "{request} disabled={disabled:?} pwsh={available}"
            );
        }
        // A reply without system text carries no tool names.
        let reply = catalog(json!({}), &[], true).unwrap();
        assert!(reply.get("system_text").is_none());
    }

    fn system_text_facts() -> Value {
        json!({
            "model": {"provider": "other-provider", "id": "gpt-5"},
            "harness": {"id": "other-harness", "facts": ["files", "shell"]},
            "tools": ["other_tool", "read", "write"],
            "idle_start": ["another-sender", "sender"]
        })
    }

    #[test]
    fn runner_guidance_token_counts() {
        for preset in CatalogPreset::ALL {
            let mut request = json!({
                "preset": preset.name(), "system_text": {"preset": preset.name()}
            });
            if preset == CatalogPreset::Head {
                request["params"] = json!({"model": {"provider": "vendor", "model": "gpt-5"}});
            }
            let reply = catalog(request, &[], true).unwrap();
            let text = reply["system_text"]["text"].as_str().unwrap();
            let tokens = aft_tokenizer::count_tokens(text).unwrap();
            assert!(tokens > 0);
            println!("runner guidance {}: {tokens} Claude tokens", preset.name());
        }
    }

    #[test]
    fn system_text_facts_are_declared_and_preserved_for_rendering() {
        assert!(describe()["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("system-text-facts/v1")));
        let facts = system_text_facts();
        let (request, _) = validate_catalog_request(json!({
            "system_text": {"preset": "head"}, "facts": facts
        }))
        .unwrap();
        assert_eq!(serde_json::to_value(request.facts.unwrap()).unwrap(), facts);
    }

    #[test]
    fn system_text_facts_leave_every_presets_text_and_catalog_bytes_unchanged() {
        let empty_facts = json!({
            "model": {"provider": "", "id": ""},
            "harness": {"id": "", "facts": []},
            "tools": [], "idle_start": []
        });
        for preset in CatalogPreset::ALL {
            for params in [
                json!({}),
                json!({"model": {"provider": "vendor", "model": "claude"}}),
                json!({"model": {"provider": "vendor", "model": "gpt-5"}}),
            ] {
                for (text_preset, text_params) in [
                    (preset.name(), json!({})),
                    ("broca", json!({"worker": false})),
                    ("broca", json!({"worker": true})),
                ] {
                    let mut body = json!({
                        "preset": preset.name(), "params": params,
                        "system_text": {"preset": text_preset, "params": text_params}
                    });
                    let without = catalog(body.clone(), &[], true).unwrap();
                    let text = without["system_text"]["text"].as_str().unwrap();
                    assert!(!text.is_empty());
                    for facts in [system_text_facts(), empty_facts.clone()] {
                        body["facts"] = facts;
                        let with = catalog(body.clone(), &[], true).unwrap();
                        assert_eq!(
                            with["system_text"]["text"].as_str().unwrap().as_bytes(),
                            text.as_bytes()
                        );
                        assert_eq!(
                            serde_json::to_vec(&with).unwrap(),
                            serde_json::to_vec(&without).unwrap()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn malformed_system_text_facts_are_refused_by_name() {
        let valid = system_text_facts();
        for facts in [Value::Null, json!(false), json!([]), json!({})] {
            let error = catalog(
                json!({"system_text": {"preset": "head"}, "facts": facts}),
                &[],
                true,
            )
            .unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert_eq!(errors::invalid_request_field(&error), Some("facts"));
        }
        for pointer in [
            "/model",
            "/model/provider",
            "/model/id",
            "/harness",
            "/harness/id",
            "/harness/facts",
            "/tools",
            "/idle_start",
        ] {
            let mut facts = valid.clone();
            *facts.pointer_mut(pointer).unwrap() = Value::Null;
            let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert_eq!(errors::invalid_request_field(&error), Some("facts"));
        }
        for pointer in ["/tools", "/idle_start", "/harness/facts"] {
            for names in [
                json!(["z", "a"]),
                json!(["a", "a"]),
                json!([""]),
                json!([null]),
            ] {
                let mut facts = valid.clone();
                *facts.pointer_mut(pointer).unwrap() = names;
                let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
                assert_eq!(error.code, "invalid_request");
                assert_eq!(errors::invalid_request_field(&error), Some("facts"));
            }
        }
        for pointer in ["", "/model", "/harness"] {
            let mut facts = valid.clone();
            facts
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("unknown".into(), json!(true));
            let error = catalog(json!({"facts": facts}), &[], true).unwrap_err();
            assert_eq!(error.code, "invalid_request");
            assert_eq!(errors::invalid_request_field(&error), Some("facts"));
        }
    }

    #[test]
    fn no_legacy_tool_name_shadows_a_role_operation() {
        // Legacy routes answer role.describe and tool.catalog and refuse the
        // other role ops before the plugin grammar runs, so a tool spelled
        // like a role op would become unreachable on legacy routes.
        let mut names: BTreeSet<String> = BTreeSet::new();
        for available in [false, true] {
            names.extend(tools(&[], available).into_iter().map(|tool| tool.name));
        }
        names.extend(METADATA.iter().map(|(name, _)| name.to_string()));
        names.extend(crate::feature_config::CANONICAL_TOOLS.map(String::from));
        for (alias, canonical) in crate::feature_config::LEGACY_TOOL_ALIASES {
            names.insert(alias.to_string());
            names.insert(canonical.to_string());
        }
        let prefixed: Vec<String> = names.iter().map(|name| format!("aft_{name}")).collect();
        names.extend(prefixed);
        for op in [
            cortexkit_role_tool_provider::ops::ROLE_DESCRIBE,
            cortexkit_role_tool_provider::ops::TOOL_CATALOG,
            cortexkit_role_tool_provider::ops::TOOL_WITHDRAW,
            cortexkit_role_tool_provider::ops::LATE_RESULTS,
            cortexkit_role_tool_provider::ops::LATE_RESULTS_ACK,
            "tool.call",
        ] {
            assert!(recognized_operation(op), "{op} is a role operation");
        }
        for name in &names {
            assert!(
                !recognized_operation(name),
                "legacy tool name {name:?} is also a role operation"
            );
        }
    }

    #[test]
    fn bind_role_versions_are_explicit_and_unknown_versions_fail_closed() {
        assert_eq!(route_role(None).unwrap(), RouteRole::Legacy);
        assert_eq!(
            route_role(Some(&BTreeMap::from([("other-role".into(), "v2".into())]))).unwrap(),
            RouteRole::Legacy
        );
        for version in ["v1", "v2", "1", ""] {
            let versions = BTreeMap::from([("tool-provider".into(), version.into())]);
            let result = route_role(Some(&versions));
            if version == "v1" {
                assert_eq!(result.unwrap(), RouteRole::ToolProviderV1);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code, "unsupported_role_version");
                assert_eq!(error.detail.unwrap()["versions"], json!(["v1"]));
            }
        }
        assert!(
            serde_json::from_value::<BTreeMap<String, String>>(json!({"tool-provider": 1}))
                .is_err()
        );
    }

    #[test]
    fn metadata_is_a_bijection_with_host_manifest_and_disable_keys() {
        let expected: BTreeSet<_> = METADATA.iter().map(|(name, _)| *name).collect();
        assert_eq!(expected.len(), 22);
        for available in [false, true] {
            let inventory = tools(&[], available);
            assert_eq!(inventory.len(), if available { 22 } else { 21 });
            for tool in &inventory {
                assert!(expected.contains(tool.name.as_str()));
                assert_eq!(tool.semantics, if tool.name == "bash" { 3 } else { 1 });
                assert!(!tool.capabilities.is_empty());
                assert!(tool.description.is_some());
                assert!(tool.input_schema.get("description").is_none());
                assert!(check_flat_schema(&tool.input_schema).is_ok());
                assert_eq!(
                    schema_digest(&tool.input_schema).unwrap(),
                    tool.schema_digest
                );
                let key = crate::tool_gate::canonical_tool_name(&tool.name).unwrap();
                let filtered = tools(&[key.into()], available);
                assert!(!filtered.iter().any(|entry| entry.name == tool.name));
                assert_eq!(filtered.len(), inventory.len() - 1);
            }
            if available {
                assert_eq!(
                    inventory
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<BTreeSet<_>>(),
                    expected
                );
            }
        }
    }

    /// Only a session with `revision_reads` on is offered `ref`, and only on
    /// read, outline and zoom; admission accepts a `ref` call from any session
    /// so the command can refuse it by name when the setting is off.
    #[test]
    fn only_revision_read_sessions_are_offered_ref() {
        for preset in CatalogPreset::ALL {
            for enabled in [false, true] {
                for tool in tools_for_session(preset, &[], true, false, enabled) {
                    let offered = tool.input_schema["properties"].get("ref").is_some();
                    let eligible = matches!(tool.name.as_str(), "read" | "outline" | "zoom");
                    assert_eq!(offered, enabled && eligible, "{preset:?} {}", tool.name);
                }
            }
        }
        // Fill the read schema's required path argument under whatever name
        // the catalog uses for it, then add `ref`.
        let read = tools_for_session(CatalogPreset::Head, &[], true, false, true)
            .into_iter()
            .find(|tool| tool.name == "read")
            .unwrap();
        let mut arguments = serde_json::Map::new();
        for name in read.input_schema["required"].as_array().unwrap() {
            arguments.insert(name.as_str().unwrap().into(), json!("src/a.rs"));
        }
        arguments.insert("ref".into(), json!("main"));
        let request = call("read", Value::Object(arguments));
        assert!(admit(&request, None, &[], true, "session", true).is_ok());
    }

    #[test]
    fn worker_shell_calls_with_old_semantics_pins_are_refused() {
        for name in ["bash", "bash_watch"] {
            let (old, current) = if name == "bash" { (1, 3) } else { (1, 2) };
            let tool = tools_for_session(CatalogPreset::Worker, &[], true, false, false)
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap();
            let arguments = if name == "bash" {
                json!({"command":"echo","description":"Print the requested test output"})
            } else {
                json!({"taskId":"bash-0123456789abcdef"})
            };
            let mut request = call(name, arguments);
            request.preset = Some("worker".into());
            request.schema_pin = Some(
                SchemaPin::new(
                    name,
                    if name == "bash" {
                        "da852fe71bf96fc7597ea7236d99a23f311dbd1d32f6ef026259c7140a70fc0a"
                    } else {
                        &tool.schema_digest
                    },
                    old,
                )
                .encode()
                .unwrap(),
            );
            let refusal = admit(&request, None, &[], true, "session", true).unwrap_err();
            if name == "bash" {
                assert_eq!(refusal.code, "tool_major_changed");
            } else {
                assert_eq!(refusal.code, "tool_semantics_changed");
                assert_eq!(
                    refusal.detail.unwrap(),
                    json!({"tool":name,"expected":old,"current":current})
                );
            }
            request.schema_pin = Some(
                SchemaPin::new(name, &tool.schema_digest, current)
                    .encode()
                    .unwrap(),
            );
            assert_eq!(
                admit(&request, None, &[], true, "session", true).unwrap(),
                CallerRole::Worker
            );
            request.schema_pin = None;
            assert_eq!(
                admit(&request, None, &[], true, "session", true).unwrap(),
                CallerRole::Worker
            );
        }
    }

    const REGENERATE_CATALOG: &str =
        "cargo test -p aft-subc --lib --locked -- subc::tool_provider::tests::regenerate_tool_provider_catalog --exact --ignored";
    const REGENERATE_PLATFORM_CATALOG: &str =
        "cargo test -p aft-subc --lib --locked -- subc::tool_provider::tests::regenerate_tool_provider_catalog_platform --exact --ignored";
    const NOTICE_TEMPLATE_VECTORS: &str = "../../test-vectors/aft-notice-templates-v1.4";

    fn notice_template_vectors() -> BTreeMap<String, String> {
        use crate::subc::runner_notices::notice_templates::{self as notices, Notice, Target};
        use sha2::{Digest, Sha256};
        let _legacy_catalog = versions::legacy_catalog();
        let mut files = BTreeMap::new();
        files.insert(
            "README.md".into(),
            concat!(
                "# AFT notice templates v1.4\n\n",
                "These opt-in `tool.catalog` replies and example `session.send` requests follow\n",
                "`aft-notice-templates-v1.3`. The `aft.repeat_call.identical` template takes\n",
                "only an `instruction` slot, so the rendered notice does not change as the\n",
                "count and span increase. The drifting template and earlier vector versions\n",
                "remain unchanged.\n\n",
                "Regenerate with `cargo test -p aft-subc --lib regenerate_notice_template_vectors -- --ignored`;\n",
                "`notice_template_vectors_match_samples` compares every byte.\n",
            ).into(),
        );
        for preset in ["head", "worker", "reader"] {
            let reply = catalog(
                json!({"preset": preset, "notice_templates": true}),
                &[],
                false,
            )
            .unwrap();
            let reply = catalog_with_linux_shell_mark(
                reply,
                CatalogPreset::parse("preset", Some(preset)).unwrap(),
            );
            files.insert(
                format!("{preset}.catalog.json"),
                format!("{}\n", serde_json::to_string_pretty(&reply).unwrap()),
            );
            let mut sends = vec![];
            let instruction = crate::response_finalize::repeat_instruction(
                preset == "worker",
                preset == "worker",
                false,
            );
            for template in notices::templates(preset) {
                let slots = match template.id.as_str() {
                    notices::CODE_SEARCH => notices::code_search_slots(Some("search"), "bash"),
                    notices::PREFER_TOOL => json!({"tool":"read", "shell":"bash"}),
                    notices::IDENTICAL => json!({"instruction":instruction}),
                    _ => json!({"count":3, "span":42, "instruction":instruction}),
                };
                let id = match template.id.as_str() {
                    notices::CODE_SEARCH => notices::CODE_SEARCH,
                    notices::PREFER_TOOL => notices::PREFER_TOOL,
                    notices::IDENTICAL => notices::IDENTICAL,
                    _ => notices::DRIFTING,
                };
                let notice = Notice::template(id, slots, String::new(), Target::Text);
                let request = super::super::runner_notices::nudge_request(
                    "example-call",
                    &notice,
                    preset,
                    1700000000000,
                    true,
                    false,
                );
                sends.push(json!({"method":"session.send", "params":request}));
            }
            files.insert(
                format!("{preset}.sends.json"),
                format!("{}\n", serde_json::to_string_pretty(&sends).unwrap()),
            );
        }
        let sums = files
            .iter()
            .map(|(path, text)| format!("{:x}  {path}\n", Sha256::digest(text.as_bytes())))
            .collect::<String>();
        files.insert("SHA256SUMS".into(), sums);
        files
    }

    #[test]
    fn notice_template_vectors_match_samples() {
        let root =
            std::path::Path::new(crate::test_support::manifest_dir()).join(NOTICE_TEMPLATE_VECTORS);
        for (path, expected) in notice_template_vectors() {
            assert_eq!(
                std::fs::read_to_string(root.join(&path)).unwrap(),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    #[ignore = "explicit sample regeneration, not a verification gate"]
    fn regenerate_notice_template_vectors() {
        let root =
            std::path::Path::new(crate::test_support::manifest_dir()).join(NOTICE_TEMPLATE_VECTORS);
        std::fs::create_dir_all(&root).unwrap();
        for (path, text) in notice_template_vectors() {
            let path = root.join(path);
            if std::fs::read_to_string(&path).as_deref().ok() != Some(text.as_str()) {
                std::fs::write(path, text).unwrap();
            }
        }
    }

    #[test]
    fn notice_templates_are_opt_in_preset_scoped_and_runner_validated() {
        use cortexkit_role_llm_runner::delivery_order::{check_plan, Template};
        for preset in ["head", "worker", "reader"] {
            let unasked = catalog(json!({"preset":preset}), &[], false).unwrap();
            let disabled = catalog(
                json!({"preset":preset, "notice_templates":false}),
                &[],
                false,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_vec(&unasked).unwrap(),
                serde_json::to_vec(&disabled).unwrap()
            );
            assert!(unasked.get("notice_templates").is_none());
            let answer = catalog(
                json!({"preset":preset, "notice_templates":true}),
                &[],
                false,
            )
            .unwrap();
            let decoded: CatalogAnswer = serde_json::from_value(answer.clone()).unwrap();
            let templates = decoded.notice_templates.unwrap();
            assert_eq!(templates.len(), if preset == "reader" { 2 } else { 4 });
            assert_ne!(answer["catalog_digest"], unasked["catalog_digest"]);
            let plan = json!({"senders":[{"module":"aft", "templates":templates}]});
            check_plan(plan.as_object().unwrap(), &["delivery_order"]).unwrap();
            for template in templates {
                let template: Template = serde_json::from_value(template).unwrap();
                if preset == "reader" {
                    let text = serde_json::to_string(&template).unwrap();
                    for forbidden in ["bash_watch", "bash_status", "bash_kill"] {
                        assert!(!text.contains(forbidden));
                    }
                }
            }
            let digest = catalog(
                json!({"preset":preset, "notice_templates":true, "digest_only":true}),
                &[],
                false,
            )
            .unwrap();
            assert_eq!(digest["catalog_digest"], answer["catalog_digest"]);
        }
    }

    /// The catalog goldens: the `head` file AFT pinned before presets existed,
    /// and one file holding the fixtures whose request names a preset: each
    /// non-head preset, and `head` with and without a model. Both are
    /// rewritten by the one helper and checked by the one golden test.
    const CATALOG_FIXTURES: &[(&str, &str)] = &[
        (
            "../aft/tests/fixtures/tool_provider_catalog.json",
            include_str!("../../../aft/tests/fixtures/tool_provider_catalog.json"),
        ),
        (
            "../aft/tests/fixtures/tool_provider_catalog_presets.json",
            include_str!("../../../aft/tests/fixtures/tool_provider_catalog_presets.json"),
        ),
    ];

    #[test]
    #[ignore = "explicit fixture regeneration, not a verification gate"]
    fn regenerate_tool_provider_catalog() {
        let _legacy_catalog = versions::legacy_catalog();
        for (relative, _) in CATALOG_FIXTURES {
            let path = std::path::Path::new(crate::test_support::manifest_dir()).join(relative);
            let mut fixtures: Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for fixture in fixtures.as_array_mut().unwrap() {
                fixture["reply"] = render_catalog_fixture(fixture);
            }
            std::fs::write(
                path,
                format!("{}\n", serde_json::to_string_pretty(&fixtures).unwrap()),
            )
            .unwrap();
        }
        std::fs::write(
            Path::new(crate::test_support::manifest_dir())
                .join("../aft/tests/fixtures/tool_provider_bash_false_catalog.json"),
            serde_json::to_vec(&bash_false_catalog(BASH_FALSE_CONFIG)).unwrap(),
        )
        .unwrap();
    }

    fn render_catalog_fixture(fixture: &Value) -> Value {
        let disabled: Vec<String> =
            serde_json::from_value(fixture["disabled_tools"].clone()).unwrap();
        catalog_for_session_with(
            fixture["request"].clone(),
            &disabled,
            fixture["powershell_available"].as_bool().unwrap(),
            remote_runs(fixture),
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            head_settings(fixture),
        )
        .unwrap()
    }

    mod catalog_platform {
        include!("../../../aft/tests/fixtures/tool_provider_catalog_platform.rs");
    }

    const BASH_FALSE_FIXTURE: &[u8] =
        include_bytes!("../../../aft/tests/fixtures/tool_provider_bash_false_catalog.json");

    #[test]
    #[ignore = "explicit fixture regeneration, not a verification gate"]
    fn regenerate_tool_provider_catalog_platform() {
        let host = std::env::consts::OS;
        let os = match host {
            "linux" => "windows",
            "macos" | "windows" => host,
            _ => panic!("no catalog goldens for {host}"),
        };
        let _legacy_catalog = versions::legacy_catalog();
        let mut overrides = serde_json::Map::new();
        let mut record = |name: &str, preset, linux: &Value, mut actual: Value| {
            if host == "linux" {
                assert_eq!(actual, *linux, "regenerate the Linux golden {name}");
                // Windows renders the same guidance as Linux. Reproduce its
                // catalog by omitting Bash's federation marker.
                catalog_platform::omit_bash_remote(&mut actual);
                let digest = catalog_content_digest(actual.clone(), preset);
                actual["generation"] = json!(digest);
                actual["catalog_digest"] = json!(digest);
            }
            let mut entry = json!({"digest": actual["catalog_digest"]});
            if linux.get("system_text") != actual.get("system_text") {
                entry["system_text"] = actual["system_text"].clone();
            }
            let expected = catalog_platform::apply_overrides(linux.clone(), &entry);
            assert!(
                serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap(),
                "{os}/{name}: {}",
                catalog_golden_difference(&expected, &actual, "reply")
            );
            assert!(overrides.insert(name.into(), entry).is_none());
        };
        for (_, raw) in CATALOG_FIXTURES {
            let fixtures: Value = serde_json::from_str(raw).unwrap();
            for fixture in fixtures.as_array().unwrap() {
                record(
                    fixture["name"].as_str().unwrap(),
                    CatalogPreset::parse("preset", fixture["request"]["preset"].as_str()).unwrap(),
                    &fixture["reply"],
                    render_catalog_fixture(fixture),
                );
            }
        }
        record(
            "legacy_bash_false",
            CatalogPreset::Head,
            &serde_json::from_slice(BASH_FALSE_FIXTURE).unwrap(),
            bash_false_catalog(BASH_FALSE_CONFIG),
        );
        let path = std::env::var_os("AFT_CATALOG_PLATFORM_OUTPUT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(crate::test_support::manifest_dir()).join(format!(
                    "../aft/tests/fixtures/tool_provider_catalog_{os}.json"
                ))
            });
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&overrides).unwrap()),
        )
        .unwrap();
    }

    #[test]
    #[ignore = "explicit fixture regeneration, not a verification gate"]
    fn regenerate_tool_provider_system_text() {
        let mut fixtures = serde_json::Map::new();
        for (disabled, worker, name) in [
            (vec![], false, "all_tools_worker_false"),
            (vec![], true, "all_tools_worker_true"),
            (vec!["bash".into()], false, "bash_disabled_worker_false"),
        ] {
            let reply = catalog(
                json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
                &disabled,
                true,
            )
            .unwrap();
            fixtures.insert(name.into(), reply["system_text"]["text"].clone());
        }
        let path = Path::new(crate::test_support::manifest_dir())
            .join("../aft/tests/fixtures/tool_provider_system_text.json");
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&fixtures).unwrap()),
        )
        .unwrap();
    }

    #[test]
    fn full_catalog_goldens_and_digest_only_have_exact_identity() {
        let _legacy_catalog = versions::legacy_catalog();
        let platform = catalog_platform::CatalogPlatform::native();
        let dir = tempfile::tempdir().unwrap();
        let overrides = text_overrides::tests::configured(
            dir.path(),
            &[("bench", r#"{"v":1,"tools":{"read":{"hidden":true}}}"#)],
        );
        assert!(overrides.advertised());
        let mut presets_seen = BTreeSet::new();
        for (_, raw) in CATALOG_FIXTURES {
            let fixtures: Value = serde_json::from_str(raw).unwrap();
            for fixture in fixtures.as_array().unwrap() {
                presets_seen.insert(
                    fixture["request"]["preset"]
                        .as_str()
                        .unwrap_or("head")
                        .to_string(),
                );
                check_catalog_golden(fixture, &platform, &Default::default());
                check_catalog_golden(fixture, &platform, &overrides);
            }
        }
        let every: BTreeSet<String> = CatalogPreset::ALL
            .iter()
            .map(|preset| preset.name().to_string())
            .collect();
        assert_eq!(presets_seen, every, "every preset has a golden");
    }

    const BASH_FALSE_CONFIG: &str = r#"{"bash":false,"edit_mode":"hashline"}"#;

    fn bash_false_catalog(doc: &str) -> Value {
        use crate::config_resolve::{resolve_config, ConfigTier};

        let result = resolve_config(&[ConfigTier {
            tier: "user".into(),
            source: "aft.jsonc".into(),
            doc: doc.into(),
        }]);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let config = result.config;
        assert!(!config.bash.enabled);
        catalog_for_session_with(
            json!({
                "preset": "head",
                "params": {"model": {"provider": "example", "model": "claude-opus-5-5"}},
                "system_text": {"preset": "head"}
            }),
            &config.disabled_tools,
            false,
            false,
            config.bash.worker_wait_max_ms,
            HeadSettings::from_config(&config),
        )
        .unwrap()
    }

    #[test]
    fn legacy_bash_false_catalog_matches_pre_migration_bytes() {
        let _legacy_catalog = versions::legacy_catalog();
        // In hashline edit mode the description names shell reads that mint
        // line tags only when Bash rewriting is enabled. Pin that wording and
        // the background tool list in the same catalog.
        let platform = catalog_platform::CatalogPlatform::native();
        let linux = serde_json::from_slice(BASH_FALSE_FIXTURE).unwrap();
        let expected = platform.expected("legacy_bash_false", &linux);
        let expected_bytes = if cfg!(target_os = "linux") {
            BASH_FALSE_FIXTURE.to_vec()
        } else {
            serde_json::to_vec(&expected).unwrap()
        };
        let rewritten = crate::config_fix::migrate_user_config_text(BASH_FALSE_CONFIG).unwrap();
        assert!(rewritten.changed);
        for (source, doc) in [
            ("legacy", BASH_FALSE_CONFIG),
            ("rewritten", rewritten.text.as_str()),
        ] {
            let reply = bash_false_catalog(doc);
            let actual = serde_json::to_vec(&reply).unwrap();
            assert!(
                actual == expected_bytes,
                "{source}: catalog bytes differ: {}",
                catalog_golden_difference(&expected, &reply, "reply")
            );
        }
    }

    /// Whether a golden is for a session that may run commands remotely
    /// (absent means it may not).
    fn remote_runs(fixture: &Value) -> bool {
        fixture["remote_runs"].as_bool().unwrap_or(false)
    }

    /// The settings a golden's runner head follows: `head_settings` overrides
    /// any of `background_bash`, `hashline` and `bash_rewrite`, and the rest
    /// are those of a project with no AFT configuration.
    fn head_settings(fixture: &Value) -> HeadSettings {
        let flag =
            |name: &str, default: bool| fixture["head_settings"][name].as_bool().unwrap_or(default);
        let defaults = HeadSettings::UNCONFIGURED;
        HeadSettings {
            background_bash: flag("background_bash", defaults.background_bash),
            hashline: flag("hashline", defaults.hashline),
            bash_rewrite: flag("bash_rewrite", defaults.bash_rewrite),
            local_secrets: flag("local_secrets", defaults.local_secrets),
            escape_sandbox: flag("escape_sandbox", defaults.escape_sandbox),
            saved_outputs: flag("saved_outputs", defaults.saved_outputs),
            program: flag("program", defaults.program),
        }
    }

    // The published notice samples use the Linux catalog. Check the native
    // omission before reconstructing those bytes on other platforms.
    fn catalog_with_linux_shell_mark(mut reply: Value, preset: CatalogPreset) -> Value {
        if !cfg!(target_os = "linux") {
            if let Some(bash) = reply["tools"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|tool| tool["name"] == "bash")
            {
                assert!(bash.get("remote").is_none());
                let fields = bash.as_object_mut().unwrap();
                // CatalogTool serializes `remote` before the other members.
                *fields = std::iter::once(("remote".into(), json!(true)))
                    .chain(std::mem::take(fields))
                    .collect();
                let digest = catalog_content_digest(reply.clone(), preset);
                reply["generation"] = json!(digest);
                reply["catalog_digest"] = json!(digest);
            }
        }
        reply
    }

    fn check_catalog_golden(
        fixture: &Value,
        platform: &catalog_platform::CatalogPlatform,
        overrides: &text_overrides::Registry,
    ) {
        let disabled: Vec<String> =
            serde_json::from_value(fixture["disabled_tools"].clone()).unwrap();
        let available = fixture["powershell_available"].as_bool().unwrap();
        let runon = remote_runs(fixture);
        let catalog = |request: Value, disabled: &[String], available: bool| {
            let (request, preset) = validate_catalog_request(request)?;
            let selected = overrides.resolve(&request)?;
            catalog_for_route_with_override(
                request,
                preset,
                disabled,
                available,
                (runon, false),
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                (false, false, false, ""),
                head_settings(fixture),
                selected.as_ref(),
            )
            .map(|rendered| rendered.answer)
        };
        let request = fixture["request"].clone();
        let actual = catalog(request.clone(), &disabled, available).unwrap();
        // The Commands paragraph names the macOS setuid limit only for
        // workers serving Bash on macOS.
        let generation = actual["generation"].clone();
        let catalog_digest = actual["catalog_digest"].clone();
        if let Some(text) = actual
            .get("system_text")
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
        {
            let serves_bash = actual["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .any(|name| name == "bash");
            let is_worker = fixture["request"]["preset"].as_str() == Some("worker");
            assert_eq!(
                text.contains(super::guidance::MACOS_PS_NOTE),
                cfg!(target_os = "macos") && is_worker && serves_bash,
                "{}",
                fixture["name"]
            );
        }
        // `runon` is in bash's schema exactly when the session may run remotely.
        let bash_has_runon = actual["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["name"] == "bash")
            .any(|tool| tool["input_schema"]["properties"].get("runon").is_some());
        assert_eq!(
            bash_has_runon,
            runon
                && actual["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "bash"),
            "{}",
            fixture["name"]
        );
        let expected = platform.expected(fixture["name"].as_str().unwrap(), &fixture["reply"]);
        assert!(
            serde_json::to_vec(&actual).unwrap() == serde_json::to_vec(&expected).unwrap(),
            "full catalog bytes differ for {}: {}; regenerate with: {}",
            fixture["name"],
            catalog_golden_difference(&expected, &actual, "reply"),
            if cfg!(target_os = "linux") {
                REGENERATE_CATALOG
            } else {
                REGENERATE_PLATFORM_CATALOG
            }
        );
        assert_eq!(generation, catalog_digest);
        let mut digest_request = request;
        digest_request["digest_only"] = json!(true);
        assert_eq!(
            catalog(digest_request, &disabled, available).unwrap(),
            json!({"generation": generation, "catalog_digest": catalog_digest})
        );
        assert_eq!(
            catalog(fixture["request"].clone(), &disabled, available).unwrap(),
            actual
        );
    }

    fn catalog_golden_difference(expected: &Value, actual: &Value, path: &str) -> String {
        match (expected, actual) {
            (Value::Object(left), Value::Object(right)) => {
                for key in left.keys().chain(right.keys()) {
                    if key == "generation" || key == "digest" || key.ends_with("_digest") {
                        continue;
                    }
                    if left.get(key) != right.get(key) {
                        if let (Some(left), Some(right)) = (left.get(key), right.get(key)) {
                            return catalog_golden_difference(
                                left,
                                right,
                                &format!("{path}.{key}"),
                            );
                        }
                        return format!("{path}.{key}: member presence differs");
                    }
                }
                format!("{path}: only digest members or serialized order differ")
            }
            (Value::Array(left), Value::Array(right)) => {
                for (index, (left, right)) in left.iter().zip(right).enumerate() {
                    if left != right {
                        return catalog_golden_difference(left, right, &format!("{path}[{index}]"));
                    }
                }
                format!(
                    "{path}: expected {} items, actual {}",
                    left.len(),
                    right.len()
                )
            }
            _ => format!("{path}: expected {expected}, actual {actual}"),
        }
    }

    #[test]
    fn broca_literals_and_preset_refusals() {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_provider_system_text.json"
        ))
        .unwrap();
        for (disabled, worker, fixture) in [
            (vec![], false, "all_tools_worker_false"),
            (vec![], true, "all_tools_worker_true"),
            (vec!["bash".into()], false, "bash_disabled_worker_false"),
        ] {
            let answer = catalog(
                json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
                &disabled,
                true,
            )
            .unwrap();
            assert_eq!(answer["system_text"]["text"], fixtures[fixture]);
            let text = answer["system_text"]["text"].as_str().unwrap();
            // A runner checks the text against `item_digest` from this reply
            // alone, as the SHA-256 hex of the exact text bytes.
            {
                use sha2::{Digest, Sha256};
                assert_eq!(
                    answer["system_text"]["item_digest"].as_str().unwrap(),
                    format!("{:x}", Sha256::digest(text.as_bytes()))
                );
            }
            // The preflight digest and the protocol crate's helper agree with
            // the independently computed item digest.
            assert_eq!(
                answer["system_text"]["preflight_digest"],
                answer["system_text"]["item_digest"]
            );
            assert_eq!(
                answer["system_text"]["item_digest"].as_str().unwrap(),
                system_text_digest(text)
            );
            assert!(!text.contains("bash_watch"));
            assert!(!text.contains("Long-running-commands"));
            assert_eq!(text.contains("wait: true"), disabled.is_empty());
        }
        for preset in ["opencode", "pi", "unknown", ""] {
            assert_eq!(
                errors::invalid_request_field(
                    &catalog(json!({"system_text": {"preset": preset}}), &[], true).unwrap_err()
                ),
                Some("system_text.preset")
            );
        }
    }

    /// AFT offers no default system text, so a system-text item without a
    /// preset is refused, byte for byte as it was while the contract's decoder
    /// still required the preset.
    #[test]
    fn system_text_without_a_preset_is_refused_as_before() {
        for body in [
            json!({"system_text": {"params": {}}}),
            json!({"preset": "worker", "system_text": {"params": {"worker": true}}}),
            // The old decoder refused the missing preset before the unknown
            // catalog preset was ever looked at.
            json!({"preset": "bogus", "system_text": {"params": {}}}),
        ] {
            let error = catalog(body, &[], true).unwrap_err();
            assert_eq!(
                serde_json::to_value(&error).unwrap(),
                serde_json::to_value(errors::invalid_request(
                    "arguments",
                    "missing field `preset`"
                ))
                .unwrap()
            );
        }
    }

    fn names(reply: &Value) -> Vec<String> {
        reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn description<'a>(reply: &'a Value, tool: &str) -> &'a str {
        reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == tool)
            .and_then(|entry| entry["description"].as_str())
            .unwrap_or_else(|| panic!("{tool} is not served"))
    }

    /// Primary-only wording in the shell launch and status help.
    const HEAD_ONLY_WORDING: &[&str] = &[
        "completion reminder",
        "end the turn",
        "end your turn",
        "remind you",
    ];

    fn preset_request(preset: &str) -> Value {
        json!({"preset": preset, "system_text": {"preset": preset}})
    }

    #[test]
    fn presetless_catalog_lists_exactly_the_served_presets() {
        let answer = catalog(json!({}), &[], false).unwrap();
        assert_eq!(answer["presets"], json!(["head", "worker", "reader"]));
        println!("PRESETLESS_CATALOG_JSON={answer}");
    }

    #[test]
    fn route_default_preserves_discovery_and_validates_matching_system_text() {
        let (request, preset) = validate_catalog_request_with_default(
            json!({"system_text":{"preset":"worker"}}),
            CatalogPreset::Worker,
        )
        .unwrap();
        assert_eq!(preset, CatalogPreset::Worker);
        assert!(request.preset.is_none());
        for explicit in ["head", "reader"] {
            let (request, preset) = validate_catalog_request_with_default(
                preset_request(explicit),
                CatalogPreset::Worker,
            )
            .unwrap();
            assert_eq!(preset.name(), explicit);
            assert_eq!(request.preset.as_deref(), Some(explicit));
        }
    }

    #[test]
    fn preset_specific_catalog_omits_presets() {
        for preset in CatalogPreset::ALL {
            let answer = catalog(json!({"preset": preset.name()}), &[], false).unwrap();
            assert!(answer.get("presets").is_none(), "{}", preset.name());
        }
    }

    #[test]
    fn head_preset_matches_presetless_content_except_discovery_and_fingerprint() {
        // Both requests serve head's tools and text. Only the preset-less
        // answer lists presets, so its content fingerprint is different.
        let without_discovery = |mut answer: Value| {
            for field in ["presets", "generation", "catalog_digest"] {
                answer.as_object_mut().unwrap().remove(field);
            }
            answer
        };
        for available in [false, true] {
            for (worker, text) in [(false, "broca"), (true, "broca"), (false, "head")] {
                let params = if text == "broca" {
                    json!({"worker": worker})
                } else {
                    json!({})
                };
                let unnamed = catalog(
                    json!({"system_text": {"preset": "broca", "params": {"worker": worker}}}),
                    &[],
                    available,
                )
                .unwrap();
                let named = catalog(
                    json!({"preset": "head", "system_text": {"preset": text, "params": params}}),
                    &[],
                    available,
                )
                .unwrap();
                assert_ne!(named["catalog_digest"], unnamed["catalog_digest"]);
                assert_eq!(
                    without_discovery(named),
                    without_discovery(unnamed),
                    "pwsh={available} worker={worker} text={text}"
                );
            }
            let bare = catalog(json!({}), &[], available).unwrap();
            assert_eq!(
                without_discovery(catalog(json!({"preset": "head"}), &[], available).unwrap()),
                without_discovery(bare.clone())
            );
            assert!(!names(&bare).contains(&"bash_watch".to_string()));
        }
    }

    #[test]
    fn worker_preset_adds_bash_watch_with_worker_wording() {
        for available in [false, true] {
            let head = catalog(preset_request("head"), &[], available).unwrap();
            let worker = catalog(preset_request("worker"), &[], available).unwrap();
            let mut expected = names(&head);
            let at = expected
                .iter()
                .position(|name| name == "bash_status")
                .unwrap()
                + 1;
            expected.insert(at, "bash_watch".into());
            assert_eq!(names(&worker), expected, "pwsh={available}");
            let watch = description(&worker, "bash_watch");
            assert!(watch.contains("Leave out timeoutMs: the watch waits as long as it can, then says the task is still running."), "{watch}");
            assert!(watch.contains("When a background task ends, its result reaches you even if you have ended your turn, so you can also end your turn and let it wake you."), "{watch}");
            let mut worded = vec!["bash", "bash_status", "bash_watch"];
            if available {
                worded.push("powershell");
            }
            for tool in worded {
                let text = description(&worker, tool).to_lowercase();
                for phrase in HEAD_ONLY_WORDING {
                    // The runner's worker watch describes how completed commands
                    // can wake it. Other tool descriptions keep their own wording.
                    if tool == "bash_watch" && *phrase == "end your turn" {
                        continue;
                    }
                    assert!(
                        !text.contains(phrase),
                        "worker {tool} says {phrase:?}: {text}"
                    );
                }
                let entry = worker["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["name"] == tool)
                    .unwrap();
                let nested = entry["input_schema"].to_string().to_lowercase();
                for phrase in HEAD_ONLY_WORDING {
                    assert!(
                        !nested.contains(phrase),
                        "worker {tool} argument says {phrase:?}"
                    );
                }
            }
            assert!(description(&worker, "bash").contains("bash_watch"));
            assert!(description(&head, "bash").contains("completion reminder"));
            // Shared tools keep their pins, so a call built against either
            // preset's catalog is admitted the same way.
            for tool in worker["tools"].as_array().unwrap() {
                if let Some(head_tool) = head["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["name"] == tool["name"])
                {
                    assert_eq!(tool["schema_digest"], head_tool["schema_digest"]);
                }
            }
            let text = worker["system_text"]["text"].as_str().unwrap();
            {
                use sha2::{Digest, Sha256};
                assert_eq!(
                    worker["system_text"]["item_digest"].as_str().unwrap(),
                    format!("{:x}", Sha256::digest(text.as_bytes()))
                );
            }
            // The preflight digest and the protocol crate's helper agree with
            // the independently computed item digest.
            assert_eq!(
                worker["system_text"]["preflight_digest"],
                worker["system_text"]["item_digest"]
            );
            assert_eq!(
                worker["system_text"]["item_digest"].as_str().unwrap(),
                system_text_digest(text)
            );
            assert!(text.contains("Pass wait: true when you need a long command's result before going on. A command that runs past that wait continues in the background, and its result reaches you when it ends, even after you end your turn. Never loop bash_status to wait."), "{text}");
            assert!(!text.contains("bash.worker_wait_max_ms"), "{text}");
            for phrase in HEAD_ONLY_WORDING {
                if *phrase == "end your turn" {
                    continue;
                }
                assert!(!text.to_lowercase().contains(phrase), "{phrase:?}: {text}");
            }
            let named: Vec<String> =
                serde_json::from_value(worker["system_text"]["tool_names"].clone()).unwrap();
            let mut served = names(&worker);
            served.sort();
            assert_eq!(named, served);
        }
        // `bash_watch` follows its own disable key and `bash`.
        for disabled in ["bash_watch", "bash"] {
            let reply = catalog(json!({"preset": "worker"}), &[disabled.into()], true).unwrap();
            assert!(
                !names(&reply).contains(&"bash_watch".to_string()),
                "{disabled}"
            );
        }
    }

    #[test]
    fn bash_catalog_descriptions_follow_served_tool_names_and_watch() {
        let head = catalog(preset_request("head"), &[], false).unwrap();
        assert!(description(&head, "bash").contains("use search (a question, or a pattern ranked by relevance), grep (every matching line), read, outline or zoom."));
        assert!(!description(&head, "bash").contains("bash_watch"));

        let request = model_request("head", "gpt-5.5");
        let head = catalog(request.clone(), &[], false).unwrap();
        let text = description(&head, "bash");
        assert!(text.contains("use search (a question, or a pattern ranked by relevance), grep (every matching line), read, outline or zoom."));
        assert!(text.contains("bash_watch is for a short remaining wait;"));

        let kept = ["bash", "search", "zoom"];
        let mut selected = request.clone();
        selected["params"]["tools"] = json!(kept);
        selected["params"]["direct"] = json!(kept);
        let narrowed = catalog(selected, &[], false).unwrap();

        let disabled: Vec<_> = names(&head)
            .into_iter()
            .filter(|name| !kept.contains(&name.as_str()))
            .map(|name| {
                crate::tool_gate::canonical_tool_name(&name)
                    .map(str::to_owned)
                    .unwrap_or(name)
            })
            .collect();
        let restricted = catalog(request, &disabled, false).unwrap();
        assert_eq!(
            names(&restricted).into_iter().collect::<BTreeSet<_>>(),
            kept.map(str::to_owned).into_iter().collect(),
        );
        assert_eq!(
            description(&narrowed, "bash"),
            description(&restricted, "bash")
        );
        let text = description(&restricted, "bash");
        assert!(text.contains(
            "use search (a question, or a pattern ranked by relevance), zoom. When a list is cut,"
        ));
        assert!(text.contains("pty: true runs interactive programs."));
        assert!(!text.contains("bash_watch"));

        let worker = catalog(
            preset_request("worker"),
            &["bash_status".into(), "aft_search".into(), "aft_zoom".into()],
            false,
        )
        .unwrap();
        let text = description(&worker, "bash");
        assert!(text.contains("then wait on it with bash_watch before you report."));
        assert!(!text.contains("bash_status"));
        assert!(text.contains("use grep (every matching line), read, outline."));
    }

    #[test]
    fn patch_catalog_drops_the_entire_diagnostics_sentence_without_inspect() {
        let head = catalog(preset_request("head"), &[], false).unwrap();
        let without_inspect =
            catalog(preset_request("head"), &["aft_inspect".into()], false).unwrap();
        assert!(names(&head).contains(&"inspect".into()));
        assert!(!names(&without_inspect).contains(&"inspect".into()));
        let with_note = description(&head, "patch");
        let without_note = description(&without_inspect, "patch");
        assert_eq!(
            with_note.strip_suffix("\n\nCall `inspect` after a batch of edits to check diagnostics; don't assume an edit result includes them."),
            Some(without_note),
        );
    }

    #[test]
    fn reader_preset_serves_only_read_tools() {
        for available in [false, true] {
            let reader = catalog(preset_request("reader"), &[], available).unwrap();
            let served: BTreeSet<String> = names(&reader).into_iter().collect();
            let expected: BTreeSet<String> =
                READER_TOOLS.iter().map(|name| name.to_string()).collect();
            assert_eq!(served, expected, "pwsh={available}");
            let text = reader["system_text"]["text"].as_str().unwrap();
            assert!(text.contains("read-only"), "{text}");
            assert!(!text.contains("Use bash"), "{text}");
        }
        let reply = catalog(json!({"preset": "reader"}), &["aft_outline".into()], true).unwrap();
        assert!(!names(&reply).contains(&"outline".to_string()));
    }

    /// References that do not exactly match the name of any tool in the reply.
    fn unresolved_references(reply: &Value) -> Vec<String> {
        let served = names(reply);
        let mut unresolved = Vec::new();
        for tool in reply["tools"].as_array().unwrap() {
            let text = tool["description"].as_str().unwrap_or_default();
            for spelled in text_overrides::explicit_tool_names(text) {
                // A code span can name a parameter rather than a tool, such as
                // `callgraph` in zoom's description.
                if tool["input_schema"]["properties"].get(spelled).is_none()
                    && !served.iter().any(|name| name == spelled)
                {
                    unresolved.push(format!("{}: {spelled}", tool["name"]));
                }
            }
        }
        unresolved
    }

    #[test]
    fn descriptions_name_only_tools_their_catalog_serves() {
        let disabled_sets: [&[&str]; 4] = [
            &[],
            &["aft_callgraph", "aft_inspect"],
            &["aft_zoom", "aft_search", "aft_safety"],
            &["aft_outline"],
        ];
        for preset in CatalogPreset::ALL {
            for disabled in disabled_sets {
                let disabled: Vec<String> = disabled.iter().map(|name| name.to_string()).collect();
                let reply = catalog(json!({"preset": preset.name()}), &disabled, true).unwrap();
                assert_eq!(
                    unresolved_references(&reply),
                    Vec::<String>::new(),
                    "{} disabled={disabled:?}",
                    preset.name()
                );
            }
        }
        // A reader catalog may serve outline, search and zoom without
        // callgraph; outline's description must not recommend callgraph then.
        let reply = catalog(
            json!({"preset": "reader"}),
            &["aft_callgraph".into(), "aft_inspect".into()],
            true,
        )
        .unwrap();
        let outline = description(&reply, "outline");
        assert!(!outline.contains("use callgraph"), "{outline}");
        assert!(
            outline.contains("prefer search + zoom on named symbols; use outline on a whole directory only for high-level structure mapping. zoom with `callgraph:true` gives one-level forward calls-out.\n"),
            "{outline}"
        );
        // Every tool served: only the spelling changes.
        let reply = catalog(json!({"preset": "reader"}), &[], true).unwrap();
        assert!(description(&reply, "outline").contains(
            "zoom with `callgraph:true` gives one-level forward calls-out; use callgraph only for reverse callers or multi-level traces."
        ));
    }

    #[test]
    fn singleton_direct_catalog_descriptions_name_only_the_selected_tool() {
        let mut unresolved = Vec::new();
        let standard = HeadSettings::UNCONFIGURED;
        for (variant, request, head) in [
            ("head", preset_request("head"), standard),
            ("worker", preset_request("worker"), standard),
            ("reader", preset_request("reader"), standard),
            ("GPT head", model_request("head", "gpt-5.5"), standard),
            (
                "Claude head",
                model_request("head", "claude-opus-5-5"),
                standard,
            ),
            (
                "hashline head",
                model_request("head", "claude-opus-5-5"),
                HeadSettings {
                    hashline: true,
                    ..standard
                },
            ),
            (
                "hashline head without bash rewrites",
                model_request("head", "claude-opus-5-5"),
                HeadSettings {
                    hashline: true,
                    bash_rewrite: false,
                    ..standard
                },
            ),
        ] {
            for enabled_arguments in [false, true] {
                let case = format!("{variant} (runon and ref: {enabled_arguments})");
                let render = |body| {
                    let (request, preset) = validate_catalog_request(body).unwrap();
                    catalog_for_route(
                        request,
                        preset,
                        &[],
                        true,
                        (enabled_arguments, enabled_arguments),
                        crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                        false,
                        head,
                    )
                    .unwrap()
                    .answer
                };
                let full = render(request.clone());
                for name in names(&full) {
                    let mut request = request.clone();
                    request["params"]["tools"] = json!([name]);
                    request["params"]["direct"] = json!([name]);
                    let selected = render(request);
                    assert_eq!(names(&selected), [name.as_str()]);
                    let before = &tool(&full, &name)["description"];
                    let after = &tool(&selected, &name)["description"];
                    if before != after {
                        println!(
                            "singleton-description {}",
                            json!({"case": case, "tool": name, "before": before, "after": after})
                        );
                    }
                    unresolved.extend(
                        unresolved_references(&selected)
                            .into_iter()
                            .map(|reference| format!("{case} {reference}")),
                    );
                }
            }
        }
        assert!(unresolved.is_empty(), "{}", unresolved.join("\n"));
    }

    #[test]
    fn paired_direct_catalog_descriptions_keep_the_other_tool_under_its_served_name() {
        for (mut request, outline, zoom) in [
            (preset_request("worker"), "outline", "zoom"),
            (model_request("head", "gpt-5.5"), "outline", "zoom"),
        ] {
            request["params"]["tools"] = json!([outline, zoom]);
            request["params"]["direct"] = json!([outline, zoom]);
            let paired = catalog(request.clone(), &[], true).unwrap();
            let text = description(&paired, outline);
            assert!(
                text.contains(&format!("specific sections with {zoom}.")),
                "{text}"
            );
            assert_eq!(unresolved_references(&paired), Vec::<String>::new());

            request["params"]["tools"] = json!([outline, zoom, "grep"]);
            assert_eq!(catalog(request, &[], true).unwrap(), paired);
        }
    }

    #[test]
    fn stock_descriptions_are_well_formed_with_each_tool_missing() {
        for request in [
            preset_request("head"),
            preset_request("worker"),
            preset_request("reader"),
            model_request("head", "gpt-5.5"),
            model_request("head", "claude-opus-5-5"),
        ] {
            let full = catalog(request.clone(), &[], true).unwrap();
            let offered = names(&full);
            for dropped in &offered {
                let selected: Vec<_> = offered.iter().filter(|name| *name != dropped).collect();
                let mut request = request.clone();
                request["params"]["tools"] = json!(selected);
                request["params"]["direct"] = json!(selected);
                let reply = catalog(request, &[], true).unwrap();
                assert!(
                    unresolved_references(&reply).is_empty(),
                    "without {dropped}: {:?}",
                    unresolved_references(&reply)
                );
                for name in selected {
                    let entry = tool(&reply, name);
                    assert_eq!(entry["schema_digest"], tool(&full, name)["schema_digest"]);
                    assert!(entry.get(description_parts::FIELD).is_none());
                    assert!(entry["input_schema"]
                        .get(description_parts::FIELD)
                        .is_none());
                    let text = entry["description"].as_str().unwrap();
                    let mut code = false;
                    for line in text.lines() {
                        if line.starts_with("```") {
                            code = !code;
                            continue;
                        }
                        if code {
                            continue;
                        }
                        assert!(
                            !line.trim_start().contains("  "),
                            "{name} without {dropped}: {line}"
                        );
                        assert!(
                            line.split('`')
                                .step_by(2)
                                .all(|prose| !prose.contains("()")),
                            "{name} without {dropped}: {line}"
                        );
                        let without_abbreviations = line.replace("e.g. ", "e.g.");
                        for sentence in without_abbreviations.split(". ") {
                            let word = sentence
                                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                                .next()
                                .unwrap();
                            // `pty: true` is a literal option, not prose. Tool names
                            // also keep their registered case at a sentence start.
                            assert!(
                                !word.starts_with(|c: char| c.is_ascii_lowercase())
                                    || sentence.starts_with("pty: true ")
                                    || (word != dropped && offered.iter().any(|name| name == word)),
                                "{name} without {dropped}: {sentence}",
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bare_tool_references_follow_the_served_set() {
        const WRITE_ADVICE: &str =
            "Use it to create files or replace whole contents; for partial edits, use the `edit` tool.";
        let reply = catalog(json!({}), &["edit".into()], true).unwrap();
        assert!(!names(&reply).contains(&"edit".to_string()));
        let write = description(&reply, "write");
        assert!(!write.contains("`edit` tool"), "{write}");
        assert!(
            write.contains("Use it to create files or replace whole contents. Write very large"),
            "{write}"
        );
        let reply = catalog(json!({}), &["read".into()], true).unwrap();
        let grep = description(&reply, "grep");
        assert!(!grep.contains("`read`"), "{grep}");
        assert!(
            grep.contains("Returns matching lines with file paths and line numbers. Always"),
            "{grep}"
        );
        // Control: with `edit` served, the advice stays word for word.
        let reply = catalog(json!({}), &[], true).unwrap();
        assert!(description(&reply, "write").contains(WRITE_ADVICE));
        assert!(description(&reply, "grep").contains("use `read` for that"));
        // The zoom parameter `callgraph` stays when the tool is turned off.
        let reply = catalog(json!({}), &["aft_callgraph".into()], true).unwrap();
        assert!(description(&reply, "zoom")
            .contains("Top-level `contextLines` and `callgraph` apply to every entry"));
    }

    /// The catalog advertises `path` for read, write and edit, but a session
    /// that started on the older catalog still sends `filePath`, possibly with
    /// that catalog's schema pin.
    #[test]
    fn old_catalog_file_path_calls_are_admitted_and_both_spellings_refused() {
        // The schema digests of the catalog that advertised `filePath`.
        const OLD_DIGESTS: [(&str, &str); 3] = [
            (
                "read",
                "ebd897cd5eb17d7ab3eaa037fafc9798cee370be1ea1309275d36cf99cca3b98",
            ),
            (
                "write",
                "183d52944d3d22b68816e38bd6bd165e8006b301b66765003240cc51f59bb1df",
            ),
            (
                "edit",
                "30cea47021d773a4abaa0409b9f1ec146a7dcac9673120fa8b372017b7575f71",
            ),
        ];
        let arguments = |name: &str, key: &str| match name {
            "read" => json!({key: "src/main.rs", "limit": 20}),
            "write" => json!({key: "src/main.rs", "content": "x"}),
            _ => json!({key: "src/main.rs", "edits": [{"oldString": "a", "newString": "b"}]}),
        };
        let reply = catalog(json!({}), &[], true).unwrap();
        for (name, old_digest) in OLD_DIGESTS {
            let entry = reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == name)
                .unwrap();
            assert!(entry["input_schema"]["properties"].get("path").is_some());
            assert!(entry["input_schema"]["properties"]
                .get("filePath")
                .is_none());
            assert_ne!(entry["schema_digest"], old_digest, "{name}");
            assert!(
                legacy_file_path_digests(name).contains(&old_digest.to_string()),
                "{name}: {:?}",
                legacy_file_path_digests(name)
            );
            for key in ["path", "filePath"] {
                admit_plain(
                    &call(name, arguments(name, key)),
                    &[],
                    true,
                    "session",
                    true,
                )
                .unwrap_or_else(|error| panic!("{name} {key}: {error:?}"));
            }
            let mut pinned = call(name, arguments(name, "filePath"));
            pinned.schema_pin = Some(SchemaPin::new(name, old_digest, 1).encode().unwrap());
            admit_plain(&pinned, &[], true, "session", true)
                .unwrap_or_else(|error| panic!("{name} old pin: {error:?}"));
            let mut both = arguments(name, "path");
            both["filePath"] = json!("src/main.rs");
            let error = admit_plain(&call(name, both), &[], true, "session", true).unwrap_err();
            assert_eq!(error.code, errors::INVALID_REQUEST, "{name}");
            assert_eq!(
                error.detail.unwrap(),
                json!({"field": "filePath", "conflicts_with": "path"})
            );
        }
        // Other tools take no `filePath`.
        let error = admit_plain(
            &call(
                "move",
                json!({"path": "a", "destination": "b", "filePath": "src"}),
            ),
            &[],
            true,
            "session",
            true,
        )
        .unwrap_err();
        assert_eq!(error.detail.unwrap()["field"], "filePath");
    }

    #[test]
    fn catalog_fingerprints_differ_across_presets_and_digest_only_agrees() {
        let mut seen = BTreeSet::new();
        for preset in CatalogPreset::ALL {
            for request in [
                json!({"preset": preset.name()}),
                preset_request(preset.name()),
            ] {
                let full = catalog(request.clone(), &[], true).unwrap();
                assert_eq!(full["generation"], full["catalog_digest"]);
                let mut digest_request = request.clone();
                digest_request["digest_only"] = json!(true);
                assert_eq!(
                    catalog(digest_request, &[], true).unwrap(),
                    json!({"generation": full["generation"], "catalog_digest": full["catalog_digest"]}),
                    "{request}"
                );
                assert!(
                    seen.insert(full["catalog_digest"].as_str().unwrap().to_string()),
                    "{request} shares a fingerprint"
                );
            }
        }
    }

    /// The rule OpenCode's host uses to give a model `patch` instead of
    /// `edit` and `write`, checked on real model ids and without regard to case.
    #[test]
    fn patch_goes_to_gpt_models_except_oss_and_gpt_4() {
        for (model, uses_patch) in [
            ("gpt-6.1-sol", true),
            ("gpt-6", true),
            ("gpt-5.5", true),
            ("GPT-5.5", true),
            ("gpt-4o", false),
            ("GPT-4o", false),
            ("gpt-oss-120b", false),
            ("claude-opus-5-5", false),
            ("gemini-3-pro", false),
            ("kimi-k3", false),
        ] {
            assert_eq!(model_uses_patch(model), uses_patch, "{model}");
        }
    }

    /// A catalog request in the shape Prefrontal core sends for a runner head.
    fn model_request(preset: &str, model: &str) -> Value {
        json!({
            "preset": preset,
            "params": {"model": {"provider": "example", "model": model}},
            "system_text": {"preset": preset},
        })
    }

    /// A runner head gets one edit family chosen by its model, no `status`,
    /// `bash_watch` beside `bash_status` while background bash is on, and bare
    /// tool names matching the manifest. Its descriptions and system text name
    /// tools only by the names it is served them under, and never an edit tool
    /// it was not offered.
    #[test]
    fn a_runner_head_gets_its_models_edit_tools_and_bare_names() {
        const EDIT_FAMILY: [&str; 3] = ["edit", "write", "patch"];
        for available in [false, true] {
            let without = catalog(preset_request("head"), &[], available).unwrap();
            for (model, served_edit_tools) in [
                ("gpt-5.5", &["patch"][..]),
                ("gpt-6.1-sol", &["patch"][..]),
                ("claude-opus-5-5", &["write", "edit"][..]),
                ("gpt-oss-120b", &["write", "edit"][..]),
                ("kimi-k3", &["write", "edit"][..]),
            ] {
                let reply = catalog(model_request("head", model), &[], available).unwrap();
                let mut expected: Vec<String> = names(&without)
                    .into_iter()
                    .filter(|name| {
                        !EDIT_FAMILY.contains(&name.as_str())
                            || served_edit_tools.contains(&name.as_str())
                    })
                    .collect();
                let at = expected
                    .iter()
                    .position(|name| name == "bash_status")
                    .unwrap()
                    + 1;
                expected.insert(at, "bash_watch".into());
                assert_eq!(names(&reply), expected, "{model} pwsh={available}");
                let absent: Vec<&str> = EDIT_FAMILY
                    .into_iter()
                    .filter(|name| !served_edit_tools.contains(name))
                    .collect();
                for tool in reply["tools"].as_array().unwrap() {
                    let text = tool["description"].as_str().unwrap_or_default();
                    for name in &absent {
                        for spelled in [
                            format!("`{name}` tool"),
                            format!("aft_{name}"),
                            format!("use `{name}`"),
                        ] {
                            assert!(
                                !text.contains(&spelled),
                                "{model}: {} names {spelled}",
                                tool["name"]
                            );
                        }
                    }
                    for alias in METADATA
                        .iter()
                        .filter_map(|(name, _)| legacy_head_tool_alias(name))
                    {
                        assert!(
                            !text.contains(alias),
                            "{model}: {} names {alias}",
                            tool["name"]
                        );
                    }
                }
                assert_eq!(unresolved_references(&reply), Vec::<String>::new());
                let text = reply["system_text"]["text"].as_str().unwrap();
                for line in [
                    "`search` is the primary code-search tool:",
                    "Then `outline` for structure → `zoom` for symbol(s).",
                    "STOP — use search (concepts, identifiers, regex, literals), read, outline, or zoom instead.",
                    "**Relationships**: callgraph for callers",
                    "**After edits**: run inspect for diagnostics;",
                    "Pass wait: true when you need a long command's result before anything else.",
                ] {
                    assert!(text.contains(line), "{model}: {text}");
                }
                // Runner heads also get the watch sentence, which a model-less
                // head cannot use because its catalog has no bash_watch.
                let bare_text = text.replace(" Block on it with bash_watch only when nothing else is left, and never loop bash_status.", "");
                assert_eq!(bare_text, without["system_text"]["text"].as_str().unwrap());
                let mut sorted = expected.clone();
                sorted.sort();
                assert_eq!(reply["system_text"]["tool_names"], json!(sorted));
            }
        }
    }

    #[test]
    fn catalog_tools_match_the_preset_and_model_matrix() {
        let reader = [
            "read",
            "grep",
            "glob",
            "search",
            "outline",
            "zoom",
            "callgraph",
            "inspect",
        ];
        let bare_extras = [
            "conflicts",
            "ast_search",
            "ast_replace",
            "delete",
            "move",
            "safety",
        ];
        for preset in ["head", "worker", "reader"] {
            for (model, edits) in [
                (Some("gpt-5.5"), &["patch"][..]),
                (Some("claude-opus-5-5"), &["edit", "write"][..]),
                (None, &["edit", "write", "patch"][..]),
            ] {
                let request = model.map_or_else(
                    || preset_request(preset),
                    |model| model_request(preset, model),
                );
                let mut expected = reader.to_vec();
                if preset != "reader" {
                    expected.extend([
                        "bash",
                        "powershell",
                        "bash_status",
                        "bash_kill",
                        "bash_write",
                    ]);
                    if preset == "worker" || model.is_some() {
                        expected.push("bash_watch");
                    }
                    expected.extend(bare_extras);
                    expected.extend(edits.iter().copied());
                }
                expected.sort_unstable();
                let reply = catalog(request, &[], true).unwrap();
                let mut actual = names(&reply);
                actual.sort_unstable();
                assert_eq!(actual, expected, "{preset} {model:?}");
                assert!(
                    !reply.to_string().contains("apply_patch"),
                    "{preset} {model:?}"
                );
            }
        }
        assert!(!names(&catalog(json!({}), &[], true).unwrap())
            .iter()
            .any(|name| name == "status"));
    }

    #[test]
    fn catalog_legacy_disable_key_hides_patch() {
        for preset in ["head", "worker"] {
            let request = model_request(preset, "gpt-5.5");
            assert!(names(&catalog(request.clone(), &[], true).unwrap())
                .iter()
                .any(|name| name == "patch"));
            let filtered = catalog(request, &["apply_patch".into()], true).unwrap();
            assert!(!names(&filtered).iter().any(|name| name == "patch"));
        }
    }

    /// The catalog digest follows the tool set: models served different tools
    /// get different digests, and models served the same tools share one, so a
    /// consumer never reuses one model's catalog for a model that needs
    /// another.
    #[test]
    fn catalog_digests_differ_by_tool_set_and_agree_within_one() {
        let full = |request: Value| catalog(request, &[], true).unwrap();
        let digest = |request: &Value| {
            let mut request = request.clone();
            request["digest_only"] = json!(true);
            catalog(request, &[], true).unwrap()["catalog_digest"].clone()
        };
        let gpt = model_request("head", "gpt-5.5");
        let other_gpt = model_request("head", "gpt-6.1-sol");
        let claude = model_request("head", "claude-opus-5-5");
        let gemini = model_request("head", "gemini-3-pro");
        let none = preset_request("head");
        // Same set: the whole answer, digest included, is the same.
        assert_eq!(full(gpt.clone()), full(other_gpt.clone()));
        assert_eq!(full(claude.clone()), full(gemini.clone()));
        let digests =
            [&gpt, &claude, &none].map(|request| full(request.clone())["catalog_digest"].clone());
        assert_ne!(digests[0], digests[1]);
        assert_ne!(digests[0], digests[2]);
        assert_ne!(digests[1], digests[2]);
        for request in [&gpt, &other_gpt, &claude, &gemini, &none] {
            assert_eq!(
                digest(request),
                full(request.clone())["catalog_digest"],
                "{request}"
            );
        }
    }

    /// `params.model` is exactly `{provider, model}` with non-empty strings;
    /// anything else is refused naming `params.model`, on every preset. Any
    /// other param beside a valid model is still refused by its own name.
    #[test]
    fn malformed_models_and_other_params_are_refused_by_name() {
        for preset in CatalogPreset::ALL {
            for model in [
                json!("gpt-5.5"),
                json!({"model": "gpt-5.5"}),
                json!({"provider": "openai", "model": ""}),
                json!({"provider": "openai", "model": "gpt-5.5", "variant": "high"}),
                json!(null),
            ] {
                let error = catalog(
                    json!({"preset": preset.name(), "params": {"model": model}}),
                    &[],
                    true,
                )
                .unwrap_err();
                assert_eq!(
                    errors::invalid_request_field(&error),
                    Some("params.model"),
                    "{} {model}",
                    preset.name()
                );
            }
            let error = catalog(
                json!({"preset": preset.name(), "params": {
                    "model": {"provider": "openai", "model": "gpt-5.5"},
                    "capabilities": [],
                }}),
                &[],
                true,
            )
            .unwrap_err();
            assert_eq!(
                errors::invalid_request_field(&error),
                Some("params.capabilities")
            );
            assert_eq!(error.message, "unsupported catalog parameter");
        }
    }

    #[test]
    fn catalog_tools_selects_final_model_names_and_keeps_their_entries() {
        let mut request = model_request("head", "gpt-5.5");
        let full = catalog(request.clone(), &[], true).unwrap();
        assert!(names(&full).contains(&"search".to_owned()));
        request["params"]["tools"] = json!(["search", "read"]);
        let selected = catalog(request.clone(), &[], true).unwrap();
        let expected: Vec<_> = full["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| matches!(tool["name"].as_str(), Some("read" | "search")))
            .collect();
        assert_eq!(selected["tools"], json!(expected));
        assert_eq!(
            selected["system_text"]["tool_names"],
            json!(["read", "search"])
        );
        let guidance = selected["system_text"]["text"].as_str().unwrap();
        assert!(guidance.contains("start with search"));
        assert!(!guidance.contains("outline"));
        assert!(!guidance.contains("**Commands**"));
        assert_ne!(selected["catalog_digest"], full["catalog_digest"]);
        request["digest_only"] = json!(true);
        assert_eq!(
            catalog(request.clone(), &[], true).unwrap(),
            json!({
                "generation": selected["generation"],
                "catalog_digest": selected["catalog_digest"],
            })
        );

        request["params"]["tools"] = json!(["aft_search", false]);
        let error = catalog(request, &[], true).unwrap_err();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("params.tools[0]")
        );
    }

    #[test]
    fn catalog_tools_keeps_rendered_entries_in_provider_order() {
        let mut request = model_request("head", "gpt-5.5");
        let full = catalog(request.clone(), &[], true).unwrap();
        let expected: Vec<_> = full["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| matches!(tool["name"].as_str(), Some("bash" | "bash_write")))
            .collect();
        assert_eq!(expected.len(), 2);
        let reversed: Vec<_> = expected.iter().rev().map(|tool| &tool["name"]).collect();
        request["params"]["tools"] = json!(reversed);
        let selected = catalog(request, &[], true).unwrap();
        assert_eq!(selected["tools"], json!(expected));
    }

    #[test]
    fn catalog_direct_renders_references_for_only_the_direct_tools() {
        let mut request = model_request("head", "gpt-5.5");
        request["params"]["tools"] = json!(["bash", "search", "zoom"]);
        request["params"]["direct"] = json!(["bash", "search"]);
        let reply = catalog(request, &[], true).unwrap();
        let text = description(&reply, "bash");
        assert!(text.contains("use search"), "{text}");
        assert!(!text.contains("zoom"), "{text}");
        assert!(unresolved_references(&reply).is_empty());
    }

    #[test]
    fn catalog_direct_matches_published_vectors() {
        let vectors: Value =
            serde_json::from_str(cortexkit_role_tool_provider::vectors::CATALOG_DIRECT_JSON)
                .unwrap();
        let request = model_request("head", "gpt-5.5");
        let full = catalog(request.clone(), &[], true).unwrap();
        let served = vectors["served"].as_array().unwrap();
        let entries = full["tools"].as_array().unwrap();
        let aliases: HashMap<_, _> = served
            .iter()
            .map(|name| name.as_str().unwrap())
            .zip(entries)
            .collect();
        assert_eq!(aliases.len(), served.len());
        let translate = |value: &mut Value| {
            if let Some(entry) = value.as_str().and_then(|name| aliases.get(name)) {
                *value = entry["name"].clone();
            }
        };
        for kind in ["accept", "refuse"] {
            for case in vectors[kind].as_array().unwrap() {
                let mut request = request.clone();
                for (key, value) in case["params"].as_object().unwrap() {
                    let mut value = value.clone();
                    if let Some(list) = value.as_array_mut() {
                        list.iter_mut().for_each(translate);
                    } else {
                        translate(&mut value);
                    }
                    request["params"][key] = value;
                }
                let direct = request["params"].get("direct").is_some();
                let reply = catalog(request, &[], true);
                if kind == "accept" {
                    // Published tool-provider conformance requires legacy selections
                    // to keep the full entries. Direct selections can reword descriptions.
                    let comparable_entry = |entry: &Value| {
                        let mut entry = entry.clone();
                        if direct {
                            entry.as_object_mut().unwrap().remove("description");
                        }
                        entry
                    };
                    let expected: Vec<_> = case["selected"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|name| comparable_entry(aliases[name.as_str().unwrap()]))
                        .collect();
                    let reply = reply.unwrap_or_else(|error| panic!("{}: {error:?}", case["name"]));
                    let actual: Vec<_> = reply["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(comparable_entry)
                        .collect();
                    assert_eq!(
                        serde_json::to_vec(&actual).unwrap(),
                        serde_json::to_vec(&expected).unwrap(),
                        "{}",
                        case["name"]
                    );
                    if direct {
                        assert!(unresolved_references(&reply).is_empty(), "{}", case["name"]);
                    }
                    if expected.is_empty() {
                        assert!(reply["system_text"]["text"].is_string());
                        assert_eq!(reply["system_text"]["tool_names"], json!([]));
                    }
                } else {
                    let error = reply.unwrap_err();
                    assert_eq!(error.code, case["error"]["code"], "{}", case["name"]);
                    assert_eq!(
                        errors::invalid_request_field(&error),
                        case["error"]["detail"]["field"].as_str(),
                        "{}",
                        case["name"]
                    );
                }
            }
        }
    }

    #[test]
    fn catalog_direct_guidance_names_only_direct_tools() {
        let mut request = model_request("head", "gpt-5.5");
        request["params"]["tools"] = json!(["inspect", "search", "callgraph"]);
        let checked = catalog(request.clone(), &[], true).unwrap();
        let checked_text = checked["system_text"]["text"].as_str().unwrap();
        request["params"]["direct"] = json!(["search"]);
        let direct = catalog(request.clone(), &[], true).unwrap();
        let text = direct["system_text"]["text"].as_str().unwrap();
        assert!(text.contains("start with search"));
        for name in ["inspect", "callgraph"] {
            assert!(checked_text.contains(name), "{checked_text}");
            assert!(!text.contains(name), "{text}");
        }
        assert_eq!(direct["system_text"]["tool_names"], json!(["search"]));
        assert_ne!(direct["catalog_digest"], checked["catalog_digest"]);

        let mut only_search = model_request("head", "gpt-5.5");
        only_search["params"]["tools"] = json!(["search"]);
        only_search["params"]["direct"] = json!(["search"]);
        assert_eq!(direct, catalog(only_search, &[], true).unwrap());
        request["digest_only"] = json!(true);
        assert_eq!(
            catalog(request, &[], true).unwrap(),
            json!({
                "generation": direct["generation"],
                "catalog_digest": direct["catalog_digest"],
            })
        );
    }

    #[test]
    fn catalog_remote_marks_shell_and_edit_only_where_their_calls_can_run() {
        let (_, preset) = validate_catalog_request(json!({"preset":"head"})).unwrap();
        let render = |hashline| {
            let (request, _) =
                validate_catalog_request(model_request("head", "claude-opus-5-5")).unwrap();
            catalog_for_route(
                request,
                preset,
                &[],
                true,
                (true, true),
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                false,
                HeadSettings {
                    hashline,
                    ..HeadSettings::UNCONFIGURED
                },
            )
            .unwrap()
            .answer
        };
        let ordinary = render(false);
        assert_eq!(tool(&ordinary, "edit")["remote"], true);
        assert_eq!(tool(&ordinary, "write")["remote"], true);
        assert!(tool(&ordinary, "read")["input_schema"]["properties"]
            .get("ref")
            .is_some());
        assert_eq!(tool(&ordinary, "read")["remote"], true);
        let bash = tool(&ordinary, "bash");
        assert!(bash["input_schema"]["properties"].get("runon").is_some());
        if cfg!(target_os = "linux") {
            assert_eq!(bash["remote"], true);
        } else {
            assert!(bash.get("remote").is_none());
        }
        let hashline = render(true);
        let edit = tool(&hashline, "edit");
        assert!(edit["input_schema"]["properties"].get("patch").is_some());
        assert!(edit.get("remote").is_none());
    }

    fn catalog_with(body: Value, head: HeadSettings) -> Value {
        catalog_for_session_with(
            body,
            &[],
            true,
            false,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            head,
        )
        .unwrap()
    }

    fn tool<'a>(reply: &'a Value, name: &str) -> &'a Value {
        reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not served"))
    }

    /// A runner head is served `bash_watch` exactly while background bash is
    /// on and `bash` is served, with the plugin's head wording and arguments
    /// less the async watches the module never delivers.
    #[test]
    fn a_runner_head_gets_bash_watch_while_background_bash_is_on() {
        let on = HeadSettings::UNCONFIGURED;
        let off = HeadSettings {
            background_bash: false,
            ..on
        };
        let request = model_request("head", "claude-opus-5-5");
        let reply = catalog_with(request.clone(), on);
        let watch = tool(&reply, "bash_watch");
        let properties = watch["input_schema"]["properties"].as_object().unwrap();
        assert_eq!(
            properties.keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                &"pattern".to_string(),
                &"taskId".to_string(),
                &"timeoutMs".to_string()
            ])
        );
        let description = watch["description"].as_str().unwrap();
        assert!(
            description.starts_with(
                "Watch a background bash task; a remote job ID works too. Use a synchronous watch for a short remaining wait. If it returns while the task is still running, do other work or let the completion notice bring the result; don't poll status."
            ),
            "{description}"
        );
        assert!(
            description.contains("let the completion reminder wake you"),
            "{description}"
        );
        for async_only in [
            "async notification",
            "Async (background:true",
            "background:true +",
        ] {
            assert!(!description.contains(async_only), "{description}");
        }
        assert!(!properties["pattern"]["description"]
            .as_str()
            .unwrap()
            .contains("background:true"));
        assert_eq!(watch["semantics"], 1);
        let worker_watch = tool(&catalog_with(preset_request("worker"), on), "bash_watch").clone();
        assert_eq!(watch.get("modes"), worker_watch.get("modes"));
        assert!(watch["reply"].is_object(), "{watch}");
        let names = names(&reply);
        let at = names.iter().position(|name| name == "bash_status").unwrap();
        assert_eq!(names[at + 1], "bash_watch");
        assert!(!names_of(&catalog_with(request.clone(), off)).contains("bash_watch"));
        for disabled in ["bash", "bash_watch"] {
            let reply = catalog_for_session_with(
                request.clone(),
                &[disabled.into()],
                true,
                false,
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                on,
            )
            .unwrap();
            assert!(!names_of(&reply).contains("bash_watch"), "{disabled}");
        }
        // A head whose request names no model is not served it, whatever the settings.
        assert!(!names_of(&catalog_with(preset_request("head"), on)).contains("bash_watch"));
    }

    fn names_of(reply: &Value) -> BTreeSet<String> {
        names(reply).into_iter().collect()
    }

    /// A pin from a runner head's `bash_watch` is admitted for a head's call,
    /// and the worker's own pin still is; a worker is never admitted the head's.
    #[test]
    fn runner_head_bash_watch_pins_are_admitted_for_head_calls() {
        let head = &RUNNER_HEAD_TOOLS.bash_watch.catalog;
        let pinned = |preset: &str, digest: &str, semantics: u64| {
            let mut request = call("bash_watch", json!({"taskId": "task", "timeoutMs": 5}));
            request.preset = Some(preset.into());
            request.schema_pin = Some(
                SchemaPin::new("bash_watch", digest, semantics)
                    .encode()
                    .unwrap(),
            );
            admit(&request, Some(ScopeKind::Head), &[], true, "session", true)
        };
        assert!(pinned("head", &head.schema_digest, head.semantics).is_ok());
        let worker = served_tools(CatalogPreset::Worker)
            .iter()
            .find(|tool| tool.catalog.name == "bash_watch")
            .unwrap();
        assert!(pinned(
            "worker",
            &worker.catalog.schema_digest,
            worker.catalog.semantics
        )
        .is_ok());
        assert!(pinned(
            "head",
            &worker.catalog.schema_digest,
            worker.catalog.semantics
        )
        .is_ok());
        assert_eq!(
            pinned("worker", &head.schema_digest, head.semantics)
                .unwrap_err()
                .code,
            errors::TOOL_SCHEMA_CHANGED
        );
        assert_eq!(
            pinned("head", &head.schema_digest, 2).unwrap_err().code,
            errors::TOOL_SEMANTICS_CHANGED
        );
    }

    /// The hashline tag rule is worded as the plugin's `hashlineTagSourceSentence`
    /// words it: the full rule ends AFT's hashline edit description, and the
    /// bash rewrites and each navigation tool are named only when present.
    #[test]
    fn hashline_tag_rule_names_only_what_the_session_has() {
        let all = |_: &str| true;
        assert_eq!(
            hashline_edit_description(Some(&hashline_tag_source_sentence(true, all))),
            crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION
                .replace("aft_zoom", "zoom")
                .replace("aft_outline", "outline")
                .replace("aft_search", "search")
        );
        assert_eq!(
            hashline_tag_source_sentence(false, |name| matches!(name, "grep" | "search")),
            "Only `read` mint hashline tags. `grep`, `search`, and conflict snippets do not. After navigation, call `read` on every file and range the patch addresses."
        );
        assert_eq!(
            hashline_tag_source_sentence(true, |name| name == "grep"),
            "Only `read` (and accepted AFT `cat`/`head`/`tail` rewrites) mint hashline tags. `grep` and conflict snippets do not. After navigation, call `read` on every file and range the patch addresses."
        );
    }

    /// In hashline edit mode a runner head whose model gets `edit` is served
    /// the hashline arm, and its system text carries the plugin's tag rule; a
    /// GPT head (no `edit`), a head without a tagged `read` and a head without
    /// a model keep the standard surface and register nothing that enables it.
    #[test]
    fn a_hashline_runner_head_gets_the_hashline_edit_and_tag_rule() {
        let hashline = HeadSettings {
            hashline: true,
            ..HeadSettings::UNCONFIGURED
        };
        let body = model_request("head", "claude-opus-5-5");
        let (request, preset) = validate_catalog_request(body.clone()).unwrap();
        let RenderedCatalog {
            answer: reply,
            registration,
            ..
        } = catalog_for_route(
            request,
            preset,
            &[],
            true,
            (false, false),
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            false,
            hashline,
        )
        .unwrap();
        assert!(registration.unwrap().effective());
        let edit = tool(&reply, "edit");
        assert_eq!(edit["input_schema"]["required"], json!(["patch"]));
        assert_eq!(
            edit["schema_digest"],
            json!(RUNNER_HEAD_TOOLS.hashline_edit.catalog.schema_digest)
        );
        assert_eq!(
            edit["description"],
            json!(crate::hashline::integration::HASHLINE_EDIT_DESCRIPTION
                .replace("aft_zoom", "zoom")
                .replace("aft_outline", "outline")
                .replace("aft_search", "search"))
        );
        let text = reply["system_text"]["text"].as_str().unwrap();
        assert!(
            text.ends_with(&format!(
                "**Hashline edit tags**: {}\n",
                hashline_tag_source_sentence(true, |_| true)
            )),
            "{text}"
        );
        // The rule names only the navigation tools and bash rewrites present.
        let reply = catalog_for_session_with(
            body.clone(),
            &["aft_zoom".into()],
            true,
            false,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            HeadSettings {
                bash_rewrite: false,
                ..hashline
            },
        )
        .unwrap();
        let rule = hashline_tag_source_sentence(false, |name| name != "zoom");
        assert!(tool(&reply, "edit")["description"]
            .as_str()
            .unwrap()
            .ends_with(&rule));
        assert!(reply["system_text"]["text"]
            .as_str()
            .unwrap()
            .contains(&rule));
        for (body, disabled) in [
            (model_request("head", "gpt-5.5"), vec![]),
            (body.clone(), vec!["read".to_string()]),
            (preset_request("head"), vec![]),
        ] {
            let (request, preset) = validate_catalog_request(body.clone()).unwrap();
            let RenderedCatalog {
                answer: reply,
                registration,
                ..
            } = catalog_for_route(
                request,
                preset,
                &disabled,
                true,
                (false, false),
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                false,
                hashline,
            )
            .unwrap();
            assert!(
                !registration.is_some_and(|registration| registration.effective()),
                "{body}"
            );
            let text = serde_json::to_string(&reply).unwrap();
            assert!(!text.contains("hashline"), "{body}");
        }
    }

    #[test]
    fn direct_hashline_edit_keeps_its_schema_and_names_only_served_tag_sources() {
        let head = HeadSettings {
            hashline: true,
            ..HeadSettings::UNCONFIGURED
        };
        let mut body = model_request("head", "claude-opus-5-5");
        let render = |body| {
            let (request, preset) = validate_catalog_request(body).unwrap();
            catalog_for_route(
                request,
                preset,
                &[],
                true,
                (false, false),
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                false,
                head,
            )
            .unwrap()
        };
        let full = render(body.clone()).answer;
        body["params"]["tools"] = json!(["edit"]);
        body["params"]["direct"] = json!(["edit"]);
        let only_edit = render(body.clone());
        assert!(only_edit.registration.unwrap().effective());
        assert_eq!(
            tool(&only_edit.answer, "edit")["schema_digest"],
            tool(&full, "edit")["schema_digest"]
        );
        let text = description(&only_edit.answer, "edit");
        assert!(!text.contains("mint hashline tags"), "{text}");
        assert!(unresolved_references(&only_edit.answer).is_empty());

        body["params"]["tools"] = json!(["edit", "read"]);
        body["params"]["direct"] = json!(["edit", "read"]);
        let paired = render(body.clone()).answer;
        let text = description(&paired, "edit");
        assert!(text.contains("Only `read` mint hashline tags."), "{text}");
        assert!(!text.contains("`grep`"), "{text}");
        assert!(unresolved_references(&paired).is_empty());

        body["params"]["tools"] = json!(["edit", "read", "bash", "grep"]);
        assert_eq!(render(body).answer, paired);
    }

    #[test]
    fn unknown_presets_are_refused_by_name() {
        for preset in [
            "main",
            "Worker",
            "",
            "broca",
            "cortexkit-conformance-undefined-preset",
        ] {
            let error = catalog(json!({"preset": preset}), &[], true).unwrap_err();
            assert_eq!(
                errors::invalid_request_field(&error),
                Some("preset"),
                "{preset}"
            );
            assert!(
                error.message.contains(&format!("{preset:?}")),
                "{}",
                error.message
            );
        }
        // The text item names the catalog's preset or the legacy `broca`.
        for (catalog_preset, text) in [("worker", "reader"), ("reader", "head"), ("head", "worker")]
        {
            let error = catalog(
                json!({"preset": catalog_preset, "system_text": {"preset": text}}),
                &[],
                true,
            )
            .unwrap_err();
            assert_eq!(
                errors::invalid_request_field(&error),
                Some("system_text.preset"),
                "{catalog_preset}/{text}"
            );
        }
        let error = catalog(
            json!({"preset": "worker", "system_text": {"preset": "worker", "params": {"worker": true}}}),
            &[],
            true,
        )
        .unwrap_err();
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("system_text.params.worker")
        );
        let legacy = catalog(
            json!({"preset": "worker", "system_text": {"preset": "broca", "params": {"worker": true}}}),
            &[],
            true,
        )
        .unwrap();
        assert_eq!(
            legacy["system_text"]["text"],
            catalog(preset_request("worker"), &[], true).unwrap()["system_text"]["text"]
        );
    }

    #[test]
    fn call_presets_resolve_by_route_kind() {
        let route_scopes = [
            None,
            Some(ScopeKind::Head),
            Some(ScopeKind::Worker),
            Some(ScopeKind::Ephemeral),
            Some(ScopeKind::Federated),
        ];
        // A named preset applies on every route kind, whatever the scope says.
        for route_scope in route_scopes {
            for preset in CatalogPreset::ALL {
                assert_eq!(
                    resolve_caller_role(Some(preset.name()), route_scope, false).unwrap(),
                    CallerRole::from_preset(preset),
                    "route_scope={route_scope:?}"
                );
                assert_eq!(
                    CallerRole::from_preset(preset).has_bash_watch(),
                    preset == CatalogPreset::Worker,
                    "route_scope={route_scope:?} preset={preset:?}"
                );
                // A named preset outranks the plugins' worker flag.
                assert_eq!(
                    resolve_caller_role(Some(preset.name()), route_scope, true).unwrap(),
                    CallerRole::from_preset(preset)
                );
            }
            // An unknown preset is refused by name on every route kind.
            for unknown in ["main", "Worker", ""] {
                let error = resolve_caller_role(Some(unknown), route_scope, false).unwrap_err();
                assert_eq!(errors::invalid_request_field(&error), Some("preset"));
                assert!(
                    error.message.contains(&format!("{unknown:?}")),
                    "{}",
                    error.message
                );
            }
        }
        // No preset on an unscoped route: the named default, or the plugins'
        // worker flag, exactly as before presets existed.
        assert_eq!(UNSCOPED_DEFAULT_PRESET, CatalogPreset::Head);
        assert_eq!(
            resolve_caller_role(None, None, false).unwrap(),
            CallerRole::Head
        );
        assert_eq!(
            resolve_caller_role(None, None, true).unwrap(),
            CallerRole::Worker
        );
        assert!(
            resolve_caller_role(None, None, true)
                .unwrap()
                .has_bash_watch(),
            "legacy plugin workers have their own bash_watch tool"
        );
        // No preset on a head or worker scope: the role the scope's owner
        // declared when it registered the scope, whatever the plugins' flag.
        // This is the MCP gateway's case: it registers each host session as a
        // head scope and sends no preset.
        for flag in [false, true] {
            assert_eq!(
                resolve_caller_role(None, Some(ScopeKind::Head), flag).unwrap(),
                CallerRole::Head,
                "flag={flag}"
            );
            assert_eq!(
                resolve_caller_role(None, Some(ScopeKind::Worker), flag).unwrap(),
                CallerRole::Worker,
                "flag={flag}"
            );
        }
        // Any other scope kind declares no role, so the call must name one.
        for route_scope in [ScopeKind::Ephemeral, ScopeKind::Federated] {
            for flag in [false, true] {
                let error = resolve_caller_role(None, Some(route_scope), flag).unwrap_err();
                assert_eq!(error.code, errors::INVALID_REQUEST);
                assert_eq!(errors::invalid_request_field(&error), Some("preset"));
            }
        }
        // Arguments never carry the role: a tool that changes something refuses
        // them as unserved, and one that only reads runs without them.
        let safety = call("safety", json!({"op":"list", "preset":"worker"}));
        assert_eq!(
            errors::invalid_request_field(
                &admit_plain(&safety, &[], true, "session", true).unwrap_err()
            ),
            Some("preset")
        );
        let mut grep = call("grep", json!({"pattern":"x", "preset":"worker"}));
        assert_eq!(
            admit(&grep, None, &[], true, "session", true).unwrap(),
            CallerRole::Head
        );
        settle_arguments("grep", &mut grep.arguments).unwrap();
        assert_eq!(grep.arguments, json!({"pattern":"x"}));
        // Through admission, the call's own `preset` member decides.
        let with_preset = |preset: Option<&str>| {
            let mut request = call("safety", json!({"op":"list"}));
            request.preset = preset.map(str::to_string);
            request
        };
        assert_eq!(
            admit(&with_preset(None), None, &[], true, "session", true).unwrap(),
            CallerRole::Head
        );
        assert_eq!(
            admit(
                &with_preset(Some("worker")),
                Some(ScopeKind::Head),
                &[],
                true,
                "session",
                true
            )
            .unwrap(),
            CallerRole::Worker
        );
        assert_eq!(
            admit(
                &with_preset(None),
                Some(ScopeKind::Head),
                &[],
                true,
                "session",
                true
            )
            .unwrap(),
            CallerRole::Head
        );
        assert_eq!(
            errors::invalid_request_field(
                &admit(
                    &with_preset(None),
                    Some(ScopeKind::Ephemeral),
                    &[],
                    true,
                    "session",
                    true
                )
                .unwrap_err()
            ),
            Some("preset")
        );
        assert_eq!(
            errors::invalid_request_field(
                &admit(&with_preset(Some("main")), None, &[], true, "session", true).unwrap_err()
            ),
            Some("preset")
        );
        let error = admit(
            &with_preset(Some("reader")),
            None,
            &[],
            true,
            "session",
            true,
        )
        .unwrap_err();
        assert_eq!(error.code, errors::UNKNOWN_TOOL);
        assert_eq!(error.detail.unwrap()["preset"], "reader");
        for preset in CatalogPreset::ALL {
            let role = CallerRole::from_preset(preset);
            assert_eq!(role.is_worker(), preset == CatalogPreset::Worker);
        }
    }

    #[test]
    fn log_capture_scoped_presetless_call_and_suppression() {
        let _serial = SCOPED_PRESET_REFUSAL_TEST_LOCK.lock().unwrap();
        let call = call("status", json!({}));
        let session = format!("preset-refusal-test-{}", std::process::id());
        let root = std::env::temp_dir().join(format!("preset-refusal-test-{}", std::process::id()));
        let channel = 42;
        let start = Instant::now();
        let (_, lines) = crate::logging::capture_log_lines(|| {
            for second in 0..5 {
                let error = admit_on_route_at(
                    &call,
                    Some(ScopeKind::Ephemeral),
                    &[],
                    true,
                    &session,
                    true,
                    &root,
                    channel,
                    start + Duration::from_secs(second),
                    false,
                )
                .unwrap_err();
                assert_eq!(errors::invalid_request_field(&error), Some("preset"));
            }
            let error = admit_on_route_at(
                &call,
                Some(ScopeKind::Ephemeral),
                &[],
                true,
                &session,
                true,
                &root,
                channel,
                start + SCOPED_PRESET_REFUSAL_WINDOW,
                false,
            )
            .unwrap_err();
            assert_eq!(errors::invalid_request_field(&error), Some("preset"));
        });

        let root = root.display().to_string();
        assert_eq!(lines.len(), 3, "captured warning lines: {lines:?}");
        let refusal = format!(
            "tool call refused because the scoped route requires a preset reason=missing_preset tool=status session_id={session} root_path={root} channel={channel}"
        );
        assert!(lines[0].ends_with(&refusal), "{}", lines[0]);
        assert!(
            lines[1].ends_with(&format!(
                "repeated tool call refusals were suppressed reason=missing_preset suppressed_count=4 session_id={session} root_path={root}"
            )),
            "{}",
            lines[1]
        );
        assert!(lines[2].ends_with(&refusal), "{}", lines[2]);
    }

    #[test]
    fn scoped_preset_refusal_state_stays_bounded_for_distinct_sessions() {
        let _serial = SCOPED_PRESET_REFUSAL_TEST_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!("preset-refusal-cap-{}", std::process::id()));
        let now = Instant::now();
        let (_, lines) = crate::logging::capture_log_lines(|| {
            for index in 0..(SCOPED_PRESET_REFUSAL_STATE_LIMIT + 100) {
                log_scoped_preset_refusal_at(
                    &format!("preset-refusal-cap-{index}"),
                    &root,
                    42,
                    "status",
                    now,
                );
            }
        });
        assert_eq!(lines.len(), SCOPED_PRESET_REFUSAL_STATE_LIMIT + 100);
        let refusals = SCOPED_PRESET_REFUSALS.lock().unwrap();
        assert!(
            refusals.len() <= SCOPED_PRESET_REFUSAL_STATE_LIMIT,
            "refusal log state grew to {} entries",
            refusals.len()
        );
    }

    #[test]
    fn a_reader_call_is_refused_every_tool_outside_its_preset() {
        let admit_reader = |name: &str, arguments: Value| {
            admit_as(
                &call(name, arguments),
                &[],
                true,
                "session",
                true,
                CallerRole::Reader,
                false,
            )
        };
        for (name, arguments) in [
            ("bash", json!({"command": "true"})),
            ("write", json!({})),
            ("edit", json!({})),
            ("delete", json!({})),
            ("move", json!({})),
        ] {
            let error = admit_reader(name, arguments).unwrap_err();
            assert_eq!(error.code, errors::UNKNOWN_TOOL, "{name}");
            assert_eq!(error.detail.as_ref().unwrap()["tool"], name);
            assert_eq!(error.detail.as_ref().unwrap()["preset"], "reader");
        }
        assert!(admit_reader("grep", json!({"pattern": "x"})).is_ok());
        // The same tools stay admitted for every other role.
        for role in [CallerRole::Head, CallerRole::Worker] {
            assert!(admit_as(
                &call("safety", json!({"op":"list"})),
                &[],
                true,
                "session",
                true,
                role,
                false
            )
            .is_ok());
        }
    }

    /// Every worker-specific behaviour in the core reads
    /// `CallerRole::is_worker`, so driving `CallerRole::Worker` through each
    /// one must change it, and `Head` must leave the primary wording.
    #[test]
    fn bash_caller_role_worker_drives_the_worker_behaviours() {
        use crate::commands::bash_orchestrate as orchestrate;
        for role in [CallerRole::Head, CallerRole::Worker] {
            let worker = role.is_worker();
            assert_eq!(
                orchestrate::blocking_wait_cap_ms(true, 1_800_000),
                Some(1_800_000),
                "{role:?} wait cap"
            );
            let promotion = orchestrate::format_promotion_message(
                "bash-1",
                None,
                15_000,
                worker,
                role.has_bash_watch(),
                crate::bash_background::BashHintNames::CATALOG,
            );
            assert_eq!(promotion.contains("won't wake you"), worker, "{promotion}");
            assert_eq!(
                promotion.contains("completion reminder"),
                !worker,
                "{promotion}"
            );
            let launch = orchestrate::format_background_launch(
                "bash-1",
                false,
                worker,
                role.has_bash_watch(),
                crate::bash_background::BashHintNames::CATALOG,
            );
            assert_eq!(launch.contains("completion reminder"), !worker, "{launch}");
            let status_context = crate::subc_format::FormatContext {
                worker_session: worker,
                bash_watch_available: Some(role.has_bash_watch()),
                ..Default::default()
            };
            let status_text = crate::subc_format::format_response_with_context(
                "bash_status",
                &crate::protocol::Response::success(
                    "status",
                    json!({"task_id": "bash-1", "status": "running", "mode": "pipes"}),
                ),
                &status_context,
            );
            assert_eq!(
                status_text.contains("bash_watch"),
                role.has_bash_watch(),
                "{role:?}: {status_text}"
            );
            let deadline = crate::tools_test_support::kill_deadline_sentence(
                Some(crate::bash_background::registry::HardKillDeadline {
                    limit_ms: 1_800_000,
                    source: crate::bash_background::registry::HardKillSource::Default,
                }),
                0,
                worker,
            );
            assert_eq!(
                deadline.contains("Keep watching to extend it, or set a longer `timeout` when launching a future command."),
                worker,
                "{deadline}"
            );
            let mut text = String::new();
            crate::response_finalize::append_repeat_breaker_reminder(
                &mut text,
                "session",
                &crate::response_finalize::repeat_breaker::RepeatIntervention {
                    tool: "bash".into(),
                    count: 10,
                    span: std::time::Duration::from_secs(60),
                    outputs_identical: true,
                },
                worker,
                role.has_bash_watch(),
            );
            assert_eq!(text.contains("bash_watch"), worker, "{text}");
            assert_eq!(
                text.contains("end the turn") || text.contains("turn must end"),
                !worker,
                "{text}"
            );
        }
    }

    #[test]
    fn scope_stamps_carrying_flow_id_decode_in_a_route_bind() {
        // `ScopeAttributes` refuses unknown fields, so a reader on an older
        // subc-protocol would refuse a stamp naming a flow. Prefrontal starts
        // sending `flow_id` only once every reader decodes it.
        let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "direct"},
            "ref": "scope-ref",
            "scope_epoch": 3,
            "kind": "worker",
            "attributes": {"agent_id": "agent", "delegates": true, "flow_id": "flow-1"},
            "owner_authorized": true,
        }))
        .unwrap();
        assert_eq!(stamp.attributes.flow_id.as_deref(), Some("flow-1"));
        let bind = {
            let mut bind =
                serde_json::to_value(subc_protocol::session::ModuleControlRequest::RouteBind {
                    route_channel: 1,
                    epoch: 1,
                    target: subc_protocol::RouteTarget::ToolProvider {
                        module_id: "aft".into(),
                    },
                    identity: subc_protocol::BindIdentity::new("runner", "session"),
                    principal: Some(subc_protocol::Principal::Direct),
                    consumer_capabilities: None,
                    admission_facts: Default::default(),
                    scope: Some(stamp.clone()),
                    role_versions: None,
                    call_mode: None,
                })
                .unwrap();
            bind["identity"]["project_root"] = serde_json::json!("/tmp/project");

            bind
        };
        let decoded: subc_protocol::session::ModuleControlRequest =
            serde_json::from_slice(&serde_json::to_vec(&bind).unwrap()).unwrap();
        let subc_protocol::session::ModuleControlRequest::RouteBind { scope, .. } = decoded else {
            panic!("expected a route bind");
        };
        assert_eq!(scope, Some(stamp));
    }

    #[test]
    fn presentation_and_nested_description_edits_do_not_move_schema_pins() {
        let mut raw: Value =
            serde_json::from_str(include_str!("../subc_tool_schemas.json")).unwrap();
        let raw_bash_digest = schema_digest(&raw["bash"]).unwrap();
        let served = tools(&[], true)
            .into_iter()
            .find(|tool| tool.name == "bash")
            .unwrap();
        assert_ne!(raw_bash_digest, served.schema_digest);
        let mut changed = served.input_schema.clone();
        changed["properties"]["command"]["description"] = json!("different nested prose");
        assert_eq!(schema_digest(&changed).unwrap(), served.schema_digest);
        assert_eq!(
            structural_schema(&changed),
            structural_schema(&served.input_schema)
        );
        raw["bash"]["description"] = json!("different top-level prose");
        assert_eq!(schema_digest(&raw["bash"]).unwrap(), raw_bash_digest);
        assert!(served.input_schema["properties"]["description"].is_object());
    }

    #[test]
    fn v1_refusal_precedence_and_served_arguments() {
        for name in ["bash_status", "bash_kill", "bash_write"] {
            let disabled = vec![name.into()];
            for arguments in [
                json!({"task_id": "task"}),
                json!({"taskId": "task"}),
                json!({"taskId": "task", "task_id": "task"}),
            ] {
                assert_eq!(
                    admit_plain(&call(name, arguments), &disabled, true, "session", true)
                        .unwrap_err()
                        .code,
                    "tool_disabled"
                );
            }
        }
        for name in [
            "configure",
            "undo_preview",
            "bash_drain_completions",
            "aft_zoom",
            "missing",
        ] {
            assert_eq!(
                admit_plain(&call(name, json!({})), &[], true, "session", true)
                    .unwrap_err()
                    .code,
                "unknown_tool"
            );
        }
        for name in ["bash", "powershell"] {
            assert_eq!(
                errors::invalid_request_field(
                    &admit_plain(
                        &call(name, json!({"command": "echo x"})),
                        &[],
                        true,
                        "",
                        true
                    )
                    .unwrap_err()
                ),
                Some("session")
            );
            // A route without a daemon scope stamp still runs plain calls.
            let mut arguments = json!({"command": "echo x"});
            if name == "bash" {
                arguments["description"] = json!("Print the requested test output");
            }
            assert!(admit_plain(&call(name, arguments), &[], true, "session", true).is_ok());
        }
        for key in [
            "foreground_orchestrate",
            "block_to_completion",
            "shell",
            "unknown",
        ] {
            let mut arguments = json!({"command": "echo x"});
            arguments[key] = if key == "shell" {
                json!("powershell")
            } else {
                json!(true)
            };
            assert_eq!(
                errors::invalid_request_field(
                    &admit_plain(&call("bash", arguments), &[], true, "session", true).unwrap_err()
                ),
                Some(key)
            );
        }
        for arguments in [
            json!({}),
            json!({"command": 1}),
            json!({"command": "echo", "description": "Print the requested test output", "timeout": 0}),
            json!({"command": "echo", "description": "Print the requested test output", "ptyRows": 61}),
        ] {
            assert_eq!(
                admit_plain(&call("bash", arguments), &[], true, "session", true)
                    .unwrap_err()
                    .code,
                "invalid_request"
            );
        }
        assert!(admit_plain(
            &call("bash", json!({"command": "echo", "description": "Print the requested test output", "wait": true})),
            &[],
            true,
            "session",
            true
        )
        .is_ok());
        assert_eq!(
            admit_plain(
                &call("powershell", json!({"command": "echo"})),
                &[],
                false,
                "session",
                true
            )
            .unwrap_err()
            .code,
            "tool_unavailable"
        );
        assert_eq!(
            admit_plain(
                &call("bash", json!({"command": "echo"})),
                &[],
                true,
                "session",
                false
            )
            .unwrap_err()
            .code,
            "capability_not_admitted"
        );
        let schema = tools(&[], true)
            .into_iter()
            .find(|tool| tool.name == "bash")
            .unwrap();
        for (digest, semantics, expected) in [
            (schema.schema_digest.as_str(), 3, None),
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                3,
                Some("tool_schema_changed"),
            ),
            (
                schema.schema_digest.as_str(),
                1,
                Some("tool_semantics_changed"),
            ),
        ] {
            let mut request = call(
                "bash",
                json!({"command": "echo", "description": "Print the requested test output"}),
            );
            request.schema_pin = Some(SchemaPin::new("bash", digest, semantics).encode().unwrap());
            let result = admit_plain(&request, &[], true, "session", true);
            match expected {
                Some(code) => assert_eq!(result.unwrap_err().code, code),
                None => assert!(result.is_ok()),
            }
        }
    }
}

#[cfg(test)]
pub(in crate::subc) mod route_tests {
    mod carrier_samples;
    #[path = "../../rich_ui/admission/route_tests.rs"]
    mod operation_admission;
    mod presetless_catalog;
    mod thalamus_fork_samples;

    use super::super::*;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIONS: AtomicUsize = AtomicUsize::new(0);
    /// Dispatches whose request carried the delegated-worker caller role.
    static WORKER_ACTIONS: AtomicUsize = AtomicUsize::new(0);
    /// The last dispatched request's command, session and parameters.
    static LAST_DISPATCH: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);
    static EXCHANGE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn tool_views_answers_current_versioned_bash_and_file_tool_pins() {
        use cortexkit_role_tool_provider::views::{ViewManifest, ViewsReply, ViewsRequest};

        let tools: Vec<_> = tools_for_session(CatalogPreset::Head, &[], false, true, false)
            .into_iter()
            .filter(|tool| matches!(tool.name.as_str(), "bash" | "edit" | "write" | "patch"))
            .collect();
        assert_eq!(tools.len(), 4);
        let pins: Vec<_> = tools
            .iter()
            .map(|tool| tool.schema_pin().encode().unwrap())
            .collect();
        let frame = exchange(
            json!({"op":"tool.views","pins":pins}),
            RouteRole::ToolProviderV1,
            "versioned-views",
            vec![],
        )
        .await;
        assert_eq!(frame.header.ty, FrameType::Response);
        let answer: Value = serde_json::from_slice(&frame.body).unwrap();
        let reply: ViewsReply = serde_json::from_value(answer.clone()).unwrap();
        reply
            .validate_for(&ViewsRequest::new(pins.clone()))
            .unwrap();
        for (tool, pin) in tools.iter().zip(pins) {
            assert!(pin.starts_with("tp2:"));
            let manifest: ViewManifest =
                serde_json::from_value(answer["views"][&pin].clone()).unwrap();
            assert!(manifest.check_pin(&pin).unwrap());
            let legacy_pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
                .encode()
                .unwrap();
            let legacy_view = super::super::tool_views::view(&legacy_pin).unwrap();
            assert_eq!(manifest.record_schema, legacy_view.record_schema);
            assert_eq!(manifest.template, legacy_view.template);
        }
    }

    #[tokio::test]
    async fn catalog_tools_serves_exact_reader_names_on_the_real_handler() {
        let (_dir, root) = test_support::test_root("reader-tool-catalog");
        let root = &root;
        let fetch = |search_name: &'static str| async move {
            exchange_with_actor(
                json!({
                    "op": "tool.catalog",
                    "preset": "reader",
                    "params": {"tools": ["read", "grep", "glob", search_name]},
                    "system_text": {"preset": "reader"},
                }),
                test_support::route_identity(root, "reader-tool-catalog"),
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("catalog must not dispatch a tool call"),
            )
            .await
        };
        let reply = fetch("search").await;
        let answer: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{answer}");
        let names: Vec<_> = answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read", "grep", "glob", "search"]);
        assert_eq!(
            answer["system_text"]["tool_names"],
            json!(["glob", "grep", "read", "search"])
        );

        let reply = fetch("aft_search").await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(
            errors::invalid_request_field(&error),
            Some("params.tools[3]")
        );
    }

    #[tokio::test]
    async fn call_uses_major_version_from_the_overridden_catalog() {
        let (_dir, root) = test_support::test_root("catalog-text-override");
        let overrides = tempfile::tempdir().unwrap();
        let mut metrics = DispatchPathMetrics::new();
        metrics.text_overrides = text_overrides::tests::configured(
            overrides.path(),
            &[(
                "bench",
                r#"{"v":1,"tools":{"read":{"description":"Benchmark read.","parameters":{"offset":null}},"grep":{"hidden":true}}}"#,
            )],
        );
        let metrics = Arc::new(metrics);
        let mut identity = test_support::route_identity(&root, "catalog-text-override");
        Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
        let ctx = test_support::test_ctx();
        let reply = exchange_with_actor(
            json!({"op":"tool.catalog","preset":"head","params":{"tools":["read"],"text_override":"bench"}}),
            identity.clone(),
            ctx.clone(),
            &metrics,
            |_, _| panic!("catalog does not dispatch tools"),
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let answer: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(answer["text_override"]["name"], "bench");
        let tools = answer["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        let tool: CatalogTool = serde_json::from_value(tools[0].clone()).unwrap();
        assert_eq!(tool.description.as_deref(), Some("Benchmark read."));
        assert!(tool.input_schema["properties"].get("offset").is_none());
        let pin = tool.schema_pin().encode().unwrap();
        static CALLED: AtomicBool = AtomicBool::new(false);
        let call = exchange_with_actor(
            json!({"op":"tool.call","preset":"head","name":"read","schema_pin":pin,"arguments":{"path":"file.txt","offset":2}}),
            identity, ctx, &metrics, |request, _| {
                assert_eq!(request.command, "read");
                assert_eq!(request.params["start_line"], 2);
                CALLED.store(true, Ordering::SeqCst);
                Response::success(request.id, json!({}))
            },
        ).await;
        assert_eq!(
            call.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&call.body)
        );
        let body: Value = serde_json::from_slice(&call.body).unwrap();
        assert_eq!(body["isError"], false, "{body}");
        assert!(CALLED.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn tool_views_every_shipped_pin_remains_servable_on_the_real_handler() {
        let baseline: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_views/shipped-v1.json"
        ))
        .unwrap();
        let pins: Vec<_> = baseline.as_object().unwrap().keys().cloned().collect();
        let frame = exchange(
            json!({"op":"tool.views","pins":pins}),
            RouteRole::ToolProviderV1,
            "view-history",
            vec![],
        )
        .await;
        assert_eq!(frame.header.ty, FrameType::Response);
        let answer: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(answer["views"].as_object().unwrap().len(), pins.len());
        for pin in pins {
            assert!(
                answer["views"][&pin].is_object(),
                "never retire served pin {pin}"
            );
            let current = &answer["views"][&pin];
            let historical = &baseline[&pin]["history"][0];
            let schema = |view: &Value| {
                serde_json::from_value::<cortexkit_role_tool_display::RecordSchema>(
                    view["record_schema"].clone(),
                )
                .unwrap()
            };
            let (current_schema, historical_schema) = (schema(current), schema(historical));
            assert!(
                current_schema == historical_schema
                    || (current_schema.is_growth_of(&historical_schema)
                        && current["template_revision"].as_u64().unwrap()
                            > historical["template_revision"].as_u64().unwrap()),
                "incompatible record schema for {pin}"
            );
            assert_eq!(
                answer["views"][&pin]["reads"],
                baseline[&pin]["history"][0]["reads"]
            );
        }
    }

    async fn exchange(
        body: Value,
        role: RouteRole,
        session: &str,
        disabled: Vec<String>,
    ) -> WriterFrame {
        let scope = serde_json::from_value(json!({"owner": {"kind": "direct"}, "ref": "scope", "scope_epoch": 1, "kind": "head", "owner_authorized": true})).unwrap();
        // Most route fixtures model a runner that names the catalog it fetched.
        // Role operations and management ops carry no preset.
        let mut body = body;
        let is_tool_call = body
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !recognized_operation(name));
        if is_tool_call && body.get("preset").is_none() {
            body["preset"] = json!("head");
        }
        exchange_with_scope(body, role, session, disabled, Some(scope)).await
    }

    async fn exchange_with_scope(
        body: Value,
        role: RouteRole,
        session: &str,
        disabled: Vec<String>,
        scope: Option<subc_protocol::scope::ScopeStamp>,
    ) -> WriterFrame {
        exchange_with_metrics(
            body,
            role,
            session,
            disabled,
            scope,
            &Arc::new(DispatchPathMetrics::new()),
        )
        .await
    }

    async fn exchange_with_metrics(
        body: Value,
        role: RouteRole,
        session: &str,
        disabled: Vec<String>,
        scope: Option<subc_protocol::scope::ScopeStamp>,
        metrics: &Arc<DispatchPathMetrics>,
    ) -> WriterFrame {
        let (_dir, root) = test_support::test_root("tool-provider-admission");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: root.clone(),
            project_root: root.as_path().into(),
            harness: "runner".into(),
            session: session.into(),
            role,
            trust: BindTrust::FirstParty,
            spawn_principal: AuthenticatedPrincipal::FirstParty,
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::new(disabled),
            scope,
            run_scope: std::sync::OnceLock::new(),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }));
        exchange_with_actor(body, identity, ctx, metrics, |request, _| {
            ACTIONS.fetch_add(1, Ordering::SeqCst);
            if request.worker_session() {
                WORKER_ACTIONS.fetch_add(1, Ordering::SeqCst);
            }
            *LAST_DISPATCH.lock().unwrap() = Some(json!({
                "command": request.command,
                "session_id": request.session_id,
                "params": request.params,
            }));
            Response::success(request.id, json!({}))
        })
        .await
    }

    async fn exchange_with_actor(
        body: Value,
        identity: RouteIdentity,
        ctx: Arc<AppContext>,
        metrics: &Arc<DispatchPathMetrics>,
        dispatch: DispatchFn,
    ) -> WriterFrame {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        exchange_frame_with_actor(frame, identity, ctx, metrics, dispatch).await
    }

    async fn exchange_frame_with_actor(
        frame: Frame,
        identity: RouteIdentity,
        ctx: Arc<AppContext>,
        metrics: &Arc<DispatchPathMetrics>,
        dispatch: DispatchFn,
    ) -> WriterFrame {
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(identity.root.clone(), ctx));
        let routes = HashMap::from([(route_key(41, 1), identity)]);
        // As on the frame loop, a scoped worker's saved confinement is read
        // off the loop first when memory cannot answer for it.
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame,
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = super::super::persistence::DatabaseWaits::default();
        let decoded = match waits.read_confinement(decoded, &routes, &executor) {
            Ok(()) => waits.next().await,
            Err(decoded) => decoded,
        };
        exchange_decoded_with_actor(decoded, &routes, &executor, metrics, dispatch).await
    }

    pub(in crate::subc) async fn exchange_decoded_with_actor(
        decoded: DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        executor: &Arc<Executor>,
        metrics: &Arc<DispatchPathMetrics>,
        dispatch: DispatchFn,
    ) -> WriterFrame {
        exchange_decoded_with_capabilities(
            decoded,
            routes,
            executor,
            metrics,
            dispatch,
            crate::subc::rich_ui::session::ProofCapabilities::from_manifest(
                &manifest::build_manifest(),
            ),
        )
        .await
    }

    pub(in crate::subc) async fn exchange_decoded_with_capabilities(
        decoded: DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        executor: &Arc<Executor>,
        metrics: &Arc<DispatchPathMetrics>,
        dispatch: DispatchFn,
        proofs: crate::subc::rich_ui::session::ProofCapabilities,
    ) -> WriterFrame {
        let (writer, mut replies) = mpsc::channel(8);
        let (bash_tx, _bash_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        let (deferred_tx, mut deferred_rx) = mpsc::unbounded_channel();
        let deferred_tx = super::super::DeferredResponseSender {
            entries: deferred_tx,
            wake: crate::pending_response::DeferredResponseWake::default(),
        };
        let frame = decoded.frame;
        handle_tool_call_with_capabilities(
            &writer,
            &frame,
            None,
            decoded.confinement,
            decoded.phase_trace,
            routes,
            &HashMap::new(),
            &crate::subc::ReclaimedRoutes::default(),
            &mut HashMap::new(),
            executor,
            &Arc::default(),
            &Arc::new(PendingDeferredSetups::default()),
            &Arc::new(Notify::new()),
            &PersistentCancelSignal::new(),
            &bash_tx,
            &touch_tx,
            metrics,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut 1,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            dispatch,
            &deferred_tx,
            false,
            1024 * 1024,
            &drain::ModuleDrainWindow::default(),
            None,
            proofs,
        )
        .await
        .unwrap();
        let mut reply = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                reply = replies.recv() => reply.unwrap(),
                entry = deferred_rx.recv() => {
                    let mut entry = entry.expect("deferred tool setup");
                    let ctx = executor.actor_context(&entry.root).unwrap();
                    let response = loop {
                        if let Some(response) = (entry.pending.poll)(&ctx) {
                            break response;
                        }
                        deferred_tx.wake.notified().await;
                    };
                    deliver_resolved_subc_response(
                        &writer, ResolvedSubcResponse { entry, response }, routes,
                        &mut HashMap::new(), executor, &Arc::default(),
                        &Arc::new(Notify::new()), metrics, 1024 * 1024,
                    ).await.unwrap();
                    replies.recv().await.unwrap()
                }
            }
        })
        .await
        .unwrap();
        reply.project_tool_result().unwrap();
        assert!(matches!(
            reply.header.ty,
            FrameType::Response | FrameType::Error | FrameType::StreamEnd
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), replies.recv())
                .await
                .is_err()
        );
        reply
    }

    fn occipital_identity(root: &ProjectRootId, role: RouteRole) -> RouteIdentity {
        let mut identity = test_support::route_identity(root, "session-s");
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.role = role;
        data.trust = BindTrust::Untrusted;
        data.scope = Some(stamp("worker"));
        data.spawn_principal = AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::Untrusted,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.as_path().into(),
            harness: data.harness.clone(),
            session_id: data.session.clone(),
            principal_id: Some("reserved:occipital".into()),
        };
        identity
    }

    #[tokio::test]
    async fn occipital_refuses_unlisted_tools_before_dispatch() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let (_dir, root) = test_support::test_root("occipital-denied");
        let mut names: Vec<_> = METADATA
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| {
                !matches!(
                    *name,
                    "read"
                        | "grep"
                        | "glob"
                        | "bash_status"
                        | "outline"
                        | "zoom"
                        | "search"
                        | "callgraph"
                )
            })
            .collect();
        names.extend([
            "aft_inspect",
            "aft_delete",
            "aft_move",
            "aft_safety",
            "future_tool",
            "configure",
            "grants.revoke",
            "call.withdraw",
        ]);
        for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
            for name in &names {
                let identity = occipital_identity(&root, role);
                let reply = exchange_with_actor(
                    json!({"name": name, "preset": "worker", "arguments": {}}),
                    identity,
                    test_support::test_ctx(),
                    &Arc::new(DispatchPathMetrics::new()),
                    |request, _| {
                        ACTIONS.fetch_add(1, Ordering::SeqCst);
                        Response::success(request.id, json!({}))
                    },
                )
                .await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(reply.header.ty, FrameType::Error, "{name}: {body}");
                assert_eq!(body["code"], "carrier_read_only", "{name}: {body}");
                assert_eq!(
                    body["message"],
                    format!(
                        "This route is read-only: {name} is not available to the rich-UI provider."
                    )
                );
                assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{name} dispatched");
            }
        }
    }

    #[tokio::test]
    async fn occipital_allowed_reads_require_versioned_operations_on_v1() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_dir, root) = test_support::test_root("occipital-allowed");
        for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
            for (name, arguments, internal) in [
                ("read", json!({"path":"main.rs"}), "read"),
                ("aft_outline", json!({"target":"main.rs"}), "outline"),
                (
                    "aft_zoom",
                    json!({"batch":[{"target":"main.rs","symbols":"main"}]}),
                    "zoom",
                ),
                ("aft_search", json!({"query":"main"}), "semantic_search"),
                ("grep", json!({"pattern":"main"}), "grep"),
                ("glob", json!({"pattern":"*.rs"}), "glob"),
                (
                    "aft_callgraph",
                    json!({"path":"main.rs","symbol":"main","op":"callers"}),
                    "callers",
                ),
            ] {
                *LAST_DISPATCH.lock().unwrap() = None;
                let identity = occipital_identity(&root, role);
                let reply = exchange_with_actor(
                    json!({"name":name,"preset":"worker","arguments":arguments}),
                    identity,
                    test_support::test_ctx(),
                    &Arc::new(DispatchPathMetrics::new()),
                    |request, _| {
                        assert!(matches!(
                            crate::access_policy::current_ask_route(),
                            crate::access_policy::AskRoute::Deny
                        ));
                        *LAST_DISPATCH.lock().unwrap() = Some(json!({
                            "command":request.command, "session":request.session(),
                        }));
                        Response::success(request.id, json!({"marker":"session-read"}))
                    },
                )
                .await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
                if role == RouteRole::ToolProviderV1 {
                    assert_eq!(
                        body,
                        super::super::rich_ui::carrier::error_body("rich_ui_op_malformed")
                    );
                    assert_eq!(*LAST_DISPATCH.lock().unwrap(), None);
                    continue;
                }
                assert_eq!(body["isError"], false, "{name}: {body}");
                assert_eq!(
                    *LAST_DISPATCH.lock().unwrap(),
                    Some(json!({"command":internal,"session":"session-s"})),
                    "{name}"
                );
            }
        }
    }

    /// The role's published fork-call samples.
    fn fork_call_vectors() -> Value {
        let (_, text) = cortexkit_role_tool_provider::vectors::FILES
            .iter()
            .find(|(file, _)| *file == "fork-calls.json")
            .expect("the role ships its fork-call samples");
        serde_json::from_str(text).unwrap()
    }

    /// A tool-provider/v1 route whose access questions go to an OpenCode
    /// plugin prompt, so an outside read on it would normally ask the person.
    fn plugin_prompt_v1_identity(root: &crate::path_identity::ProjectRootId) -> RouteIdentity {
        RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: root.clone(),
            project_root: root.as_path().into(),
            harness: "opencode".into(),
            session: "head-session".into(),
            role: RouteRole::ToolProviderV1,
            trust: BindTrust::FirstParty,
            spawn_principal: AuthenticatedPrincipal::FirstParty,
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::new(Vec::new()),
            scope: None,
            run_scope: std::sync::OnceLock::new(),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }))
    }

    /// Records the ask route a call ran under, then answers as the access
    /// policy answers a read outside the project: a route that cannot ask
    /// refuses, any other route reads.
    fn outside_read_dispatch(request: crate::protocol::RawRequest, _: &AppContext) -> Response {
        use crate::access_policy::AskRoute;
        let route = crate::access_policy::current_ask_route();
        let label = match &route {
            AskRoute::Plugin { .. } => "plugin".to_owned(),
            AskRoute::Fork { tool } => format!("fork:{tool}"),
            other => format!("{other:?}"),
        };
        *LAST_DISPATCH.lock().unwrap() = Some(json!(label));
        let outside = std::path::Path::new("/outside/protected.txt");
        crate::access_policy::unasked_refusal(
            &route,
            &request.id,
            outside,
            outside,
            crate::access_policy::AccessOperation::Read,
        )
        .unwrap_or_else(|| Response::success(request.id, json!({"text": "found"})))
    }

    async fn fork_exchange(body: Value) -> (FrameType, Value, Option<Value>) {
        let (_dir, root) = test_support::test_root("fork-calls");
        *LAST_DISPATCH.lock().unwrap() = None;
        let reply = exchange_with_actor(
            body,
            plugin_prompt_v1_identity(&root),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            outside_read_dispatch,
        )
        .await;
        let dispatched = LAST_DISPATCH.lock().unwrap().take();
        (
            reply.header.ty,
            serde_json::from_slice(&reply.body).unwrap(),
            dispatched,
        )
    }

    /// A call without `fork_id` runs exactly as before, under its route's
    /// own prompt. A fork call to a marked tool runs under a route that
    /// refuses instead of asking, answered with the role's ERROR, and a fork
    /// call to an unmarked tool or with a malformed marker never runs. The
    /// refusals are compared with the role's published samples.
    #[tokio::test]
    async fn fork_calls_refuse_instead_of_asking_and_plain_calls_are_unchanged() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let vectors = fork_call_vectors();
        let [unmarked, needs_consent] = [&vectors["refusals"][0], &vectors["refusals"][1]];
        assert_eq!(unmarked["name"], "unmarked");
        assert_eq!(needs_consent["name"], "needs consent");

        let plain =
            json!({"op": "tool.call", "name": "read", "arguments": {"path": "protected.txt"}});
        let (ty, body, dispatched) = fork_exchange(plain).await;
        assert_eq!(ty, FrameType::Response, "{body}");
        assert_eq!(dispatched, Some(json!("plugin")));

        let (ty, body, dispatched) = fork_exchange(needs_consent["call"].clone()).await;
        assert_eq!(ty, FrameType::Error, "{body}");
        assert_eq!(body, needs_consent["error"]);
        assert_eq!(dispatched, Some(json!("fork:read")));

        let (ty, body, dispatched) = fork_exchange(unmarked["call"].clone()).await;
        assert_eq!(ty, FrameType::Error, "{body}");
        assert_eq!(body, unmarked["error"]);
        assert_eq!(dispatched, None, "an unmarked tool must not run");

        let mut malformed = vectors["call"].clone();
        malformed["fork_id"] = json!("not valid");
        let (ty, body, dispatched) = fork_exchange(malformed).await;
        assert_eq!(ty, FrameType::Error, "{body}");
        let error: ErrorBody = serde_json::from_value(body).unwrap();
        assert_eq!(errors::invalid_request_field(&error), Some("fork_id"));
        assert_eq!(dispatched, None, "a malformed marker must not run");
    }

    #[tokio::test]
    async fn occipital_refuses_future_tools_by_default() {
        let (_dir, root) = test_support::test_root("occipital-future-tool");
        for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
            let reply = exchange_with_actor(
                json!({"name":"future_tool","preset":"worker","arguments":{}}),
                occipital_identity(&root, role),
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("unknown tools must not dispatch"),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{body}");
            assert_eq!(body["code"], "carrier_read_only", "{body}");
        }
    }

    #[tokio::test]
    async fn occipital_tool_refusal_precedes_target_refusal_for_both_result_bodies() {
        let (_dir, root) = test_support::test_root("occipital-refusal-order");
        for tool_result_body in [false, true] {
            for name in ["write", "future_tool"] {
                for target in ["https://example.com/doc", "issue://123", "pr://123"] {
                    let mut identity = occipital_identity(&root, RouteRole::ToolProviderV1);
                    Arc::get_mut(&mut identity.0).unwrap().tool_result_body = tool_result_body;
                    let reply = exchange_with_actor(
                        json!({"name":name,"preset":"worker","arguments":{"path":target,"content":"never written"}}),
                        identity, test_support::test_ctx(), &Arc::new(DispatchPathMetrics::new()),
                        |_, _| panic!("forbidden tool must not dispatch"),
                    ).await;
                    let body: Value = serde_json::from_slice(&reply.body).unwrap();
                    assert_eq!(reply.header.ty, FrameType::Error, "{body}");
                    assert_eq!(body["code"], "carrier_read_only", "{body}");
                    assert_eq!(body["message"], format!("This route is read-only: {name} is not available to the rich-UI provider."));
                }
            }
        }
    }

    #[tokio::test]
    async fn occipital_unpublished_read_uses_closed_carrier_body() {
        let _manifest = super::super::rich_ui::authorization::set_test_manifest_for_test(None);
        let (_dir, root) = test_support::test_root("occipital-tool-result");
        let mut identity = occipital_identity(&root, RouteRole::ToolProviderV1);
        Arc::get_mut(&mut identity.0).unwrap().tool_result_body = true;
        let reply = exchange_with_actor(
            json!({"name":"read","preset":"worker","arguments":{"path":"local.txt","rich_ui_op":"read@1"}}),
            identity,
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("unpublished operations must not dispatch"),
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(
            body,
            super::super::rich_ui::carrier::error_body("operation_version_unsupported")
        );
        super::super::rich_ui::carrier::validate_body(None, &body).unwrap();
    }

    #[tokio::test]
    async fn occipital_refuses_management_operations_and_spoofed_identity() {
        let (_dir, root) = test_support::test_root("occipital-operations");
        for operation in [
            "grants.revoke",
            "grants.list",
            "call.withdraw",
            "call.pull",
            "configure",
            "health.digest",
            "bg_events",
            "future.operation",
        ] {
            let reply = exchange_with_actor(
                json!({"op":operation,"principal":"reserved:broca","params":{}}),
                occipital_identity(&root, RouteRole::ToolProviderV1),
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("refused operation must not dispatch"),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{operation}: {body}");
            assert_eq!(body["code"], "carrier_read_only", "{operation}: {body}");
        }
    }

    async fn occipital_network_target_case(name: &str, target: &str, kind: &str) {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let (_dir, root) = test_support::test_root("occipital-network-target");
        let arguments = match name {
            "read" => json!({"path": target}),
            "aft_outline" => json!({"target": target}),
            "aft_zoom" => json!({"batch":[{"target":target,"symbols":"Overview"}]}),
            _ => panic!("unexpected target-bearing tool"),
        };
        for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                occipital_identity(&root, role),
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, _| {
                    ACTIONS.fetch_add(1, Ordering::SeqCst);
                    Response::success(request.id, json!({}))
                },
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{name} {target}: {body}");
            assert_eq!(body["code"], "carrier_read_only", "{body}");
            assert_eq!(body["message"], format!("This route is read-only: {kind} targets are not available to the rich-UI provider."));
            assert_eq!(
                ACTIONS.load(Ordering::SeqCst),
                0,
                "network target dispatched"
            );
        }
    }

    macro_rules! network_target_test {
        ($test:ident, $tool:literal, $target:literal, $kind:literal) => {
            #[tokio::test]
            async fn $test() {
                occipital_network_target_case($tool, $target, $kind).await;
            }
        };
    }

    network_target_test!(
        occipital_denies_read_issue_target,
        "read",
        "issue://123",
        "issue://"
    );
    network_target_test!(occipital_denies_read_pr_target, "read", "pr://123", "pr://");
    network_target_test!(
        occipital_denies_outline_http_target,
        "aft_outline",
        "http://example.com/doc",
        "URL"
    );
    network_target_test!(
        occipital_denies_outline_https_target,
        "aft_outline",
        "https://example.com/doc",
        "URL"
    );
    network_target_test!(
        occipital_denies_outline_issue_target,
        "aft_outline",
        "issue://123",
        "issue://"
    );
    network_target_test!(
        occipital_denies_outline_pr_target,
        "aft_outline",
        "pr://123",
        "pr://"
    );
    network_target_test!(
        occipital_denies_zoom_http_target,
        "aft_zoom",
        "http://example.com/doc",
        "URL"
    );
    network_target_test!(
        occipital_denies_zoom_https_target,
        "aft_zoom",
        "https://example.com/doc",
        "URL"
    );
    network_target_test!(
        occipital_denies_zoom_issue_target,
        "aft_zoom",
        "issue://123",
        "issue://"
    );
    network_target_test!(
        occipital_denies_zoom_pr_target,
        "aft_zoom",
        "pr://123",
        "pr://"
    );

    #[tokio::test]
    async fn occipital_network_target_aliases_cannot_bypass_admission() {
        let (_dir, root) = test_support::test_root("occipital-target-aliases");
        for (name, arguments) in [
            ("read", json!({"path":"issue://123"})),
            ("outline", json!({"target":["local.rs", "pr://123"]})),
            (
                "zoom",
                json!({"path":"http://example.com/doc","symbol":"Overview"}),
            ),
            (
                "zoom",
                json!({"url":"https://example.com/doc","symbols":"Overview"}),
            ),
            ("zoom", json!({"path":"pr://123","symbol":"1"})),
            (
                "zoom",
                json!({"targets":[{"url":"https://example.com/doc","symbol":"Overview"}]}),
            ),
            (
                "zoom",
                json!({"targets":{"path":"issue://123","symbol":"1"}}),
            ),
            (
                "zoom",
                json!({"batch":"[{\"target\":\"https://example.com/doc\",\"symbols\":\"Overview\"}]"}),
            ),
            (
                "zoom",
                json!({"batch":[{"target":"local.rs","symbols":"main"},{"url":"pr://123","symbols":"1"}]}),
            ),
        ] {
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                occipital_identity(&root, RouteRole::Legacy),
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("remote target alias must not dispatch"),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{name}: {body}");
            assert_eq!(body["code"], "carrier_read_only", "{name}: {body}");
        }
    }

    #[tokio::test]
    async fn occipital_target_restrictions_do_not_affect_normal_routes() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let (_dir, root) = test_support::test_root("normal-network-target");
        for (name, targets) in [
            ("read", vec!["issue://123", "pr://123"]),
            (
                "outline",
                vec![
                    "http://example.com/doc",
                    "https://example.com/doc",
                    "issue://123",
                    "pr://123",
                ],
            ),
            (
                "zoom",
                vec![
                    "http://example.com/doc",
                    "https://example.com/doc",
                    "issue://123",
                    "pr://123",
                ],
            ),
        ] {
            for target in targets {
                let arguments = match name {
                    "read" => json!({"path": target}),
                    "outline" => json!({"target": target}),
                    _ => json!({"batch":[{"target":target,"symbols":"Overview"}]}),
                };
                let mut identity = test_support::route_identity(&root, "normal-session");
                Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
                let reply = exchange_with_actor(
                    json!({"name":name,"preset":"worker","arguments":arguments}),
                    identity,
                    test_support::test_ctx(),
                    &Arc::new(DispatchPathMetrics::new()),
                    |request, _| {
                        ACTIONS.fetch_add(1, Ordering::SeqCst);
                        Response::success(request.id, json!({}))
                    },
                )
                .await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(
                    reply.header.ty,
                    FrameType::Response,
                    "{name} {target}: {body}"
                );
                assert_eq!(body["isError"], false, "{body}");
            }
        }
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 10);
    }

    #[tokio::test]
    async fn occipital_catalog_is_filtered_before_digest_and_system_text() {
        let (_dir, root) = test_support::test_root("occipital-catalog");
        let ctx = test_support::test_ctx();
        for preset in ["head", "worker"] {
            let identity = occipital_identity(&root, RouteRole::ToolProviderV1);
            let reply = exchange_with_actor(
                json!({"op":"tool.catalog","preset":preset,"system_text":{"preset":preset}}),
                identity.clone(),
                ctx.clone(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("catalog must not dispatch"),
            )
            .await;
            let catalog: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{catalog}");
            let names: std::collections::BTreeSet<_> = catalog["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect();
            let expected: std::collections::BTreeSet<_> = [
                "read",
                "outline",
                "zoom",
                "search",
                "grep",
                "glob",
                "callgraph",
                "bash_status",
                "bash_watch",
            ]
            .into_iter()
            .collect();
            assert_eq!(names, expected);
            let text_names: std::collections::BTreeSet<_> = catalog["system_text"]["tool_names"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(text_names, expected);
            let digest = remote_policy::catalog(
                json!({"preset":preset,"system_text":{"preset":preset},"digest_only":true}),
                &identity,
                &ctx,
            )
            .unwrap();
            assert_eq!(digest["catalog_digest"], catalog["catalog_digest"]);
            let mut disabled = occipital_identity(&root, RouteRole::ToolProviderV1);
            Arc::get_mut(&mut disabled.0).unwrap().disabled_tools = Arc::new(vec!["read".into()]);
            let limited =
                remote_policy::catalog(json!({"preset":preset}), &disabled, &ctx).unwrap();
            assert!(!limited["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "read"));
            assert_ne!(limited["catalog_digest"], catalog["catalog_digest"]);
            assert!(remote_policy::catalog(
                json!({"preset":preset,"params":{"mode":"full"}}),
                &identity,
                &ctx
            )
            .is_err());
        }
    }

    #[tokio::test]
    async fn occipital_caller_claim_does_not_restrict_other_principals() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let (_dir, root) = test_support::test_root("not-occipital");
        let reply = exchange_with_actor(
            json!({"name":"write", "preset":"worker", "arguments":{"path":"x","content":"x"}, "principal":"reserved:occipital"}),
            test_support::route_identity(&root, "session-s"),
            test_support::test_ctx(), &Arc::new(DispatchPathMetrics::new()),
            |request, _| { ACTIONS.fetch_add(1, Ordering::SeqCst); Response::success(request.id, json!({})) },
        ).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn occipital_task_observation_is_limited_to_bound_session() {
        use crate::bash_background::persistence::{
            create_task_layout, write_task_at, PersistedTask,
        };
        use crate::protocol::BgTaskStatus;

        let (dir, root) = test_support::test_root("occipital-tasks");
        let ctx = test_support::test_ctx();
        let storage = dir.path().join("tasks");
        for (session, id, output) in [
            ("session-s", "bash-0123456789abcdef", "own-output-marker"),
            (
                "session-other",
                "bash-fedcba9876543210",
                "foreign-output-marker",
            ),
        ] {
            // Allocate the bundle through the locked production path so the
            // session directory is non-empty before the detached persisted-task
            // GC from the first replay can see it. A bare task_paths +
            // write_task leaves an empty session directory that the sweep can
            // remove between creation and the first file write.
            let task = create_task_layout(&storage, session, id).unwrap();
            let paths = &task.paths;
            let mut metadata = PersistedTask::starting(
                id.into(),
                session.into(),
                "echo output".into(),
                root.as_path().into(),
                Some(root.as_path().into()),
                None,
                false,
                false,
            );
            metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            write_task_at(&task, &metadata).unwrap();
            std::fs::write(&paths.stdout, output).unwrap();
            std::fs::write(&paths.stderr, "").unwrap();
            std::fs::write(&paths.exit, "0\n").unwrap();
            ctx.bash_background()
                .replay_session(&storage, session)
                .unwrap();
        }
        for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
            for name in ["bash_status", "bash_watch"] {
                for (id, own) in [
                    ("bash-0123456789abcdef", true),
                    ("bash-fedcba9876543210", false),
                ] {
                    let identity = occipital_identity(&root, role);
                    let reply = exchange_with_actor(
                        json!({"name":name,"preset":"worker","arguments":{"taskId":id}}),
                        identity,
                        ctx.clone(),
                        &Arc::new(DispatchPathMetrics::new()),
                        |request, ctx| crate::commands::bash_status::handle(&request, ctx),
                    )
                    .await;
                    let body: Value = serde_json::from_slice(&reply.body).unwrap();
                    assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
                    if role == RouteRole::ToolProviderV1 {
                        assert_eq!(
                            body,
                            super::super::rich_ui::carrier::error_body("rich_ui_op_malformed")
                        );
                        continue;
                    }
                    let rendered = body.to_string();
                    if own {
                        assert_eq!(body["isError"], false, "{name}: {body}");
                        assert!(rendered.contains("own-output-marker"), "{name}: {body}");
                    } else {
                        assert_eq!(body["isError"], true, "{name}: {body}");
                        assert!(
                            !rendered.contains("foreign-output-marker"),
                            "{name}: {body}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn task_notices_plain_dispatch_and_finalizer_keep_the_bound_caller() {
        use crate::bash_background::persistence::{
            create_task_layout, write_task_at, PersistedTask,
        };
        use crate::bash_background::{BgTaskStatus, TaskIdentity};

        let _guard = EXCHANGE_LOCK.lock().await;
        let (dir, root) = test_support::test_root("task-notices-plain-dispatch");
        let ctx = test_support::test_ctx();
        let session = "moved-session";
        let task_id = "bash-0123456789abcdef";
        let storage = dir.path().join("tasks");
        let task = create_task_layout(&storage, session, task_id).unwrap();
        let mut metadata = PersistedTask::starting(
            task_id.into(),
            session.into(),
            "printf owned-notice".into(),
            root.as_path().into(),
            Some(root.as_path().into()),
            None,
            true,
            false,
        );
        metadata.launching_identity = Some(TaskIdentity {
            principal: Some("reserved:thalamus-harness".into()),
            harness: "opencode".into(),
            session: session.into(),
        });
        metadata.harness = Some("opencode".into());
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task_at(&task, &metadata).unwrap();
        std::fs::write(&task.paths.stdout, "owned-notice\n").unwrap();
        std::fs::write(&task.paths.stderr, "").unwrap();
        std::fs::write(&task.paths.exit, "0\n").unwrap();
        ctx.bash_background()
            .replay_session(&storage, session)
            .unwrap();

        for name in ["bash_drain_completions", "read"] {
            for (principal, harness, owns) in [
                ("direct", "opencode", false),
                ("reserved:thalamus-harness", "pi", false),
                ("reserved:thalamus-harness", "opencode", true),
            ] {
                let mut identity = test_support::route_identity_with_harness(
                    &root,
                    session,
                    BindTrust::FirstParty,
                    harness,
                );
                if let AuthenticatedPrincipal::RouteBind {
                    principal_id,
                    harness: bound_harness,
                    ..
                } = &mut Arc::get_mut(&mut identity.0).unwrap().spawn_principal
                {
                    *principal_id = Some(principal.into());
                    *bound_harness = harness.into();
                }
                let arguments = if name == "read" {
                    json!({"path":"plain-file.txt"})
                } else {
                    json!({})
                };
                let reply = exchange_with_actor(
                    json!({"name":name,"preset":"worker","arguments":arguments}),
                    identity,
                    ctx.clone(),
                    &Arc::new(DispatchPathMetrics::new()),
                    |request, ctx| {
                        let caller = TaskIdentity::current()
                            .expect("ordinary dispatch retains its route identity");
                        assert_eq!(caller.session, request.session());
                        if request.command == "bash_drain_completions" {
                            crate::commands::bash_drain_completions::handle(&request, ctx)
                        } else {
                            let mut response = Response::success(&request.id, json!({}));
                            crate::response_finalize::attach_bg_completions(
                                &mut response,
                                ctx,
                                request.session(),
                                "read",
                            );
                            // Legacy replies carry rendered text, not metadata added
                            // after rendering. Expose the finalizer's selection here.
                            response.data = json!({"content": response.data.to_string()});
                            response
                        }
                    },
                )
                .await;
                assert_eq!(reply.header.ty, FrameType::Response);
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(
                    body["isError"], false,
                    "{name} {principal}/{harness}: {body}"
                );
                assert_eq!(
                    body.to_string().contains(task_id),
                    owns,
                    "{name} {principal}/{harness}: {body}"
                );
            }
        }
    }

    fn task_poll_identity(root: &ProjectRootId, session: &str, carrier: bool) -> RouteIdentity {
        let mut identity = if carrier {
            occipital_identity(root, RouteRole::ToolProviderV1)
        } else {
            test_support::route_identity(root, session)
        };
        let data = Arc::get_mut(&mut identity.0).unwrap();
        // Exercise the observation handlers through the legacy decoder while
        // v1 carrier operation versions remain unpublished.
        data.role = if carrier {
            RouteRole::Legacy
        } else {
            RouteRole::ToolProviderV1
        };
        data.scope = Some(stamp("worker"));
        data.session = session.into();
        if let AuthenticatedPrincipal::RouteBind { session_id, .. } = &mut data.spawn_principal {
            *session_id = session.into();
        }
        identity
    }

    async fn task_poll_deadline_case(name: &str) {
        use crate::bash_background::persistence::read_task;
        for carrier in [true, false] {
            let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
            ctx.update_config(|config| config.bash.worker_wait_max_ms = 3_600_000);
            let root = ProjectRootId::from_path(dir.path()).unwrap();
            let before = std::fs::read(&task.paths().json).unwrap();
            let before_limit = read_task(&task.paths().json).unwrap().timeout_ms.unwrap();
            let ctx = Arc::new(ctx);
            let mut arguments = json!({"taskId":task.task_id()});
            if name == "bash_watch" {
                arguments["timeoutMs"] = json!(1);
            }
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                task_poll_identity(&root, &task.session_id(), carrier),
                ctx.clone(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, ctx| crate::commands::bash_status::handle(&request, ctx),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
            assert_eq!(body["isError"], false, "{name}: {body}");
            let after = read_task(&task.paths().json).unwrap();
            let live_limit = ctx
                .bash_background()
                .hard_kill_deadline(&task.task_id(), &task.session_id())
                .unwrap()
                .limit_ms;
            if carrier {
                assert_eq!(
                    after.timeout_ms,
                    Some(before_limit),
                    "carrier {name} changed the persisted deadline"
                );
                assert_eq!(
                    live_limit, before_limit,
                    "carrier {name} changed the live deadline"
                );
                assert_eq!(
                    std::fs::read(&task.paths().json).unwrap(),
                    before,
                    "carrier {name} rewrote task metadata"
                );
            } else {
                assert!(
                    after.timeout_ms.unwrap() > before_limit,
                    "worker {name} did not persist its renewal"
                );
                assert!(live_limit > before_limit, "worker {name} did not renew");
            }
        }
    }

    #[tokio::test]
    async fn occipital_status_does_not_renew_but_worker_status_does() {
        task_poll_deadline_case("bash_status").await;
    }

    #[tokio::test]
    async fn occipital_watch_does_not_renew_but_worker_watch_does() {
        task_poll_deadline_case("bash_watch").await;
    }

    #[tokio::test]
    async fn occipital_watch_does_not_acknowledge_worker_completion() {
        use crate::bash_background::{
            persistence::{read_task, write_task},
            BgTaskStatus,
        };
        for carrier in [true, false] {
            let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
            {
                let mut state = task.lock_state().unwrap();
                state
                    .metadata_mut()
                    .mark_terminal(BgTaskStatus::Completed, Some(0), None);
                state.metadata_mut().completion_delivered = false;
                write_task(&task.paths().json, state.metadata()).unwrap();
            }
            let root = ProjectRootId::from_path(dir.path()).unwrap();
            let reply = exchange_with_actor(
                json!({"name":"bash_watch","preset":"worker","arguments":{"taskId":task.task_id(),"timeoutMs":1}}),
                task_poll_identity(&root, &task.session_id(), carrier), Arc::new(ctx),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("watch uses the deferred handler"),
            ).await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["isError"], false, "{body}");
            assert_eq!(
                read_task(&task.paths().json).unwrap().completion_delivered,
                !carrier,
                "only the worker's watch may acknowledge its completion"
            );
        }
    }

    #[tokio::test]
    async fn occipital_cold_task_reads_do_not_register_or_rewrite_tasks() {
        for name in ["bash_status", "bash_watch"] {
            let (dir, original, task) = crate::tools_test_support::wait_fixture(None);
            std::fs::write(&task.paths().stdout, "observed-output-marker").unwrap();
            std::fs::write(&task.paths().stderr, "").unwrap();
            let ctx = Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                original.config().as_ref().clone(),
            ));
            let root = ProjectRootId::from_path(dir.path()).unwrap();
            let before = std::fs::read(&task.paths().json).unwrap();
            let mut arguments = json!({"taskId":task.task_id()});
            if name == "bash_watch" {
                arguments["pattern"] = json!("observed-output-marker");
                arguments["timeoutMs"] = json!(100);
            }
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                task_poll_identity(&root, &task.session_id(), true),
                ctx.clone(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, ctx| crate::commands::bash_status::handle(&request, ctx),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
            assert_eq!(body["isError"], false, "{name}: {body}");
            if name == "bash_watch" {
                assert!(
                    body.to_string().contains("observed-output-marker"),
                    "{name}: {body}"
                );
            } else {
                assert!(body.to_string().contains("running"), "{name}: {body}");
            }
            assert!(
                ctx.bash_background()
                    .task_for_test(&task.task_id())
                    .is_none(),
                "carrier {name} registered the task and could re-arm its durable watches"
            );
            assert_eq!(
                std::fs::read(&task.paths().json).unwrap(),
                before,
                "carrier {name} rewrote the task bundle"
            );
        }
    }

    #[tokio::test]
    async fn carried_unconfined_non_shell_is_refused_after_ledger_wait_and_older_epoch_save() {
        carried_unconfined_after_ledger_wait(
            "write",
            json!({"filePath":"action","content":"x"}),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn carried_unconfined_bash_is_refused_after_ledger_wait_and_older_epoch_save() {
        carried_unconfined_after_ledger_wait(
            "bash",
            json!({"command":"true", "description":"Run the ledger fixture"}),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn carried_unconfined_bash_is_refreshed_after_ledger_wait_and_unrelated_catalog_save() {
        carried_unconfined_after_ledger_wait(
            "bash",
            json!({"command":"git status --porcelain", "description":"Read the fixture status"}),
            false,
        )
        .await;
    }

    async fn carried_unconfined_after_ledger_wait(name: &str, arguments: Value, inherited: bool) {
        for memoized in [false, true] {
            let (dir, root) = test_support::test_root("carried-policy-ledger-wait");
            let ctx = test_support::test_ctx();
            ctx.set_db(Arc::new(crate::db::DbMutex::new(
                crate::db::open(&dir.path().join("aft.db")).unwrap(),
            )));
            let mut older = test_support::route_identity(&root, "worker");
            let inner = Arc::get_mut(&mut older.0).unwrap();
            inner.role = RouteRole::ToolProviderV1;
            inner.scope = Some(stamp("worker"));
            inner.spawn_principal = AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 41,
                route_epoch: 1,
                project_root: root.as_path().into(),
                harness: inner.harness.clone(),
                session_id: inner.session.clone(),
                principal_id: Some("reserved:worker".into()),
            };
            remote_policy::catalog(json!({"preset":"worker"}), &older, &ctx).unwrap();
            let mut newer = test_support::route_identity(&root, "worker");
            let inner = Arc::get_mut(&mut newer.0).unwrap();
            inner.role = older.role;
            inner.scope = older.scope.clone();
            inner.scope.as_mut().unwrap().scope_epoch += 1;
            inner.spawn_principal = older.spawn_principal.clone();
            if memoized {
                assert_eq!(remote_policy::confined(&ctx, &newer), Ok(false));
            }
            let executor = Arc::new(Executor::new());
            assert!(executor.register_actor(root.clone(), ctx.clone()));
            let routes = HashMap::from([(route_key(41, 1), newer.clone())]);
            let decoded = DecodedFrame {
                parsed_body: Default::default(),
                confinement: None,
                launch_restore: None,
                codemode_policies: None,
                frame: Frame::build(
                    FrameType::Request,
                    control_flags(),
                    41,
                    1,
                    7,
                    serde_json::to_vec(&json!({"name":name,"arguments":arguments,
                        "preset":"worker","call_key":"carried-policy"}))
                    .unwrap(),
                )
                .unwrap(),
                phase_trace: PhaseTrace::new(Instant::now()),
            };
            let mut waits = persistence::DatabaseWaits::default();
            let decoded = match waits.read_confinement(decoded, &routes, &executor) {
                Ok(()) => waits.next().await,
                Err(decoded) => decoded,
            };
            assert_eq!(
                decoded.confinement.as_ref().map(|read| &read.read),
                Some(&Ok(false))
            );

            // Hold the keyed call in the ledger lane through a catalog save.
            // A save for either scope invalidates the carried negative, but
            // only a save for the older epoch can fence this worker.
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let held = executor.submit_async(
                root,
                crate::executor::Lane::CallLedger,
                "held-ledger-lane".into(),
                Box::new(move |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                    Response::success("held-ledger-lane", json!({}))
                }),
            );
            started_rx.await.unwrap();
            let (edge, mut ready) = LedgerEdge::new();
            let (writer, _replies) = mpsc::channel(8);
            let metrics = Arc::new(DispatchPathMetrics::new());
            assert!(edge
                .defer(decoded, &routes, &executor, &writer, &metrics)
                .is_ok());
            assert!(ready.try_recv().is_err());
            if !inherited {
                Arc::get_mut(&mut older.0)
                    .unwrap()
                    .scope
                    .as_mut()
                    .unwrap()
                    .scope_ref = "unrelated-scope".into();
            }
            remote_policy::catalog(
                json!({"preset":"worker","params":{"confine":"root"}}),
                &older,
                &ctx,
            )
            .unwrap();
            assert_eq!(remote_policy::confinement_from_memory(&ctx, &newer), None);
            release_tx.send(()).unwrap();
            held.await.unwrap();
            let decoded = tokio::time::timeout(Duration::from_secs(30), ready.recv())
                .await
                .unwrap()
                .unwrap();
            let cancel = edge.waiting_cancel_signal(&decoded.frame).unwrap();
            assert!(waits
                .refresh_ledger_confinement(decoded, &newer, &executor, cancel)
                .is_ok());
            let result = tokio::time::timeout(Duration::from_secs(5), waits.next_with_step())
                .await
                .unwrap();
            assert!(
                result.ledger_waited,
                "policy refresh must not re-enter ledger admission"
            );
            let decoded = result.frame;
            assert!(!edge.finish_waiting(&decoded.frame));
            let mut admitted_name = name.to_owned();
            let admission = admit_confined_call_name(
                &executor,
                &newer,
                &mut admitted_name,
                decoded.confinement.as_ref(),
            );
            if !inherited {
                assert!(
                    admission.is_ok(),
                    "a catalog save for another scope must not refuse {name}: {admission:?}"
                );
                continue;
            }
            assert_eq!(
                admission.unwrap_err().code,
                "tool_not_offered_confined",
                "{name}, memoized={memoized}"
            );
            let reply =
                exchange_decoded_with_actor(decoded, &routes, &executor, &metrics, |request, _| {
                    Response::success(request.id, json!({}))
                })
                .await;
            assert_eq!(
                reply.header.ty,
                FrameType::Error,
                "{name}, memoized={memoized}"
            );
            let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(
                error.code, "tool_not_offered_confined",
                "{name}, memoized={memoized}"
            );
        }
    }

    #[tokio::test]
    async fn untrusted_shell_capability_refusal_precedes_unavailable_confinement() {
        for opening in [false, true] {
            for keyed in [false, true] {
                let (_dir, root) = test_support::test_root("untrusted-shell-policy-order");
                let ctx = test_support::test_ctx();
                ctx.mark_database_runtime_initializing_for_test();
                if !opening {
                    ctx.finish_database_runtime_error("unreadable database".into(), false);
                }
                let mut identity = test_support::route_identity(&root, "session");
                let inner = Arc::get_mut(&mut identity.0).unwrap();
                inner.role = RouteRole::ToolProviderV1;
                inner.trust = BindTrust::Untrusted;
                inner.consumer_elicitation_capable = false;
                inner.scope = Some(stamp("worker"));
                let mut body = json!({"name":"bash", "arguments":{"command":"true"}});
                if keyed {
                    body["call_key"] = json!("no-elicitation");
                }
                // With `opening`, the database never finishes opening, so a
                // refusal that waited for it would hang past any bound. The
                // generous bound only absorbs actor startup on a loaded
                // Windows runner, where one second was not enough.
                let reply = tokio::time::timeout(
                    Duration::from_secs(15),
                    exchange_with_actor(
                        body,
                        identity,
                        ctx,
                        &Arc::new(DispatchPathMetrics::new()),
                        |_, _| panic!("a refused shell must never dispatch"),
                    ),
                )
                .await
                .expect("a capability refusal must not wait for the database");
                assert_eq!(reply.header.ty, FrameType::Error);
                let error: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(error["code"], "capability_not_admitted");
            }
        }
    }

    #[cfg(unix)]
    fn runner_restore_context(root: &std::path::Path) -> Arc<AppContext> {
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.join("project")),
                storage_dir: Some(root.join("storage")),
                harness: Some(crate::harness::Harness::Runner),
                experimental_bash_background: true,
                ..crate::config::Config::default()
            },
        ));
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        ctx.bash_background()
            .set_harness(crate::harness::Harness::Runner);
        ctx.bash_background()
            .set_db_pool(Arc::new(crate::db::DbMutex::new(
                crate::db::open(&root.join("storage/aft.db")).unwrap(),
            )));
        ctx
    }

    #[cfg(unix)]
    fn runner_restore_principal(project: &std::path::Path) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: project.into(),
            harness: "runner".into(),
            session_id: "runner-restore".into(),
            principal_id: Some("reserved:broca".into()),
        }
    }

    /// Invoked in a separate libtest process by the restore regression. A
    /// normal test run does nothing; only the explicit fixture directory can
    /// create storage or a child, never the operator's storage root.
    #[cfg(unix)]
    #[test]
    fn runner_restore_process_fixture() {
        let Some(root) = std::env::var_os("AFT_TEST_RUNNER_RESTORE_DIR") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let ctx = runner_restore_context(&root);
        let request: crate::protocol::RawRequest = serde_json::from_value(json!({
            "id": "runner-start", "command": "bash", "session_id": "runner-restore",
            "params": { "command": format!("printf 'stdout before restart\\n'; printf 'stderr before restart\\n' >&2; {}; printf 'stdout after restart\\n'; printf 'stderr after restart\\n' >&2; {}", crate::test_gate::gate("release", "sleep 0.05"), crate::test_gate::gate("finish", "sleep 0.05")),
                "background": true, "compressed": true },
        })).unwrap();
        let response = crate::sandbox_spawn::with_authenticated_principal(
            runner_restore_principal(&root.join("project")),
            || crate::commands::bash::handle(&request, &ctx),
        );
        assert!(response.success, "{:?}", response.data);
        let task_id = response.data["task_id"].as_str().unwrap();
        let paths = crate::bash_background::persistence::resolve_task(
            &root.join("storage/runner"),
            "runner-restore",
            task_id,
        )
        .unwrap()
        .paths;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !std::fs::read_to_string(&paths.stderr)
            .unwrap()
            .contains("stderr before restart")
        {
            assert!(Instant::now() < deadline, "fixture produced no output");
            std::thread::sleep(Duration::from_millis(10));
        }
        let request: crate::protocol::RawRequest = serde_json::from_value(json!({
            "id": "runner-initial-output", "command": "bash_status", "session_id": "runner-restore",
            "params": { "task_id": task_id, "output_offset": 0, "stderr_offset": 0 },
        }))
        .unwrap();
        let initial = crate::commands::bash_status::handle(&request, &ctx);
        assert!(initial.success, "{:?}", initial.data);
        std::fs::write(
            root.join("initial-status.json"),
            serde_json::to_vec(&initial.data).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("task-id"), task_id).unwrap();
        ctx.bash_background().detach();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_tool_provider_restore_preserves_minted_task_output_across_processes() {
        use crate::bash_background::persistence::{read_exit_marker, read_task, resolve_task};
        use base64::Engine;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "subc::tool_provider::route_tests::runner_restore_process_fixture",
                "--nocapture",
            ])
            .env("AFT_TEST_RUNNER_RESTORE_DIR", &root)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        let task_id = std::fs::read_to_string(root.join("task-id")).unwrap();
        let initial: Value =
            serde_json::from_slice(&std::fs::read(root.join("initial-status.json")).unwrap())
                .unwrap();
        assert_eq!(initial["status"], "running");
        for stream in ["stdout", "stderr"] {
            assert!(
                initial["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{stream} before restart")),
                "{initial}"
            );
        }
        let mut offsets = [0, 0];
        let task_storage = root.join("storage/runner");
        let task = resolve_task(&task_storage, "runner-restore", &task_id).unwrap();
        let metadata = read_task(&task.paths.json).unwrap();
        let key = metadata.call_key.as_ref().unwrap();
        assert_eq!(key.requester, "reserved:broca");
        assert_eq!(key.key, task_id);
        assert!(key.minted);
        assert!(!metadata.sandbox_native);
        assert!(task.paths.sandbox_unavailable.exists());

        // Ensure cleanup even when an output assertion fails, and never leave
        // a detached fixture command running past this test.
        struct StopChild(i32);
        impl Drop for StopChild {
            fn drop(&mut self) {
                unsafe {
                    libc::killpg(self.0, libc::SIGKILL);
                }
            }
        }
        let _stop = StopChild(metadata.pgid.unwrap());
        let ctx = runner_restore_context(&root);
        let project_id = ProjectRootId::from_path(&project).unwrap();
        let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: project_id,
            project_root: project.clone(),
            harness: "runner".into(),
            session: "runner-restore".into(),
            role: RouteRole::ToolProviderV1,
            trust: BindTrust::FirstParty,
            spawn_principal: runner_restore_principal(&project),
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::default(),
            scope: None,
            run_scope: std::sync::OnceLock::new(),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }));
        // Wait on filesystem evidence, not on the command's completion. The
        // old AFT process has exited while the detached shell keeps writing.
        let deadline = Instant::now() + Duration::from_secs(15);
        while !std::fs::read_to_string(&task.paths.stderr)
            .unwrap()
            .contains("stderr before restart")
        {
            assert!(Instant::now() < deadline, "fixture produced no output");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for phase in ["before", "after"] {
            if phase == "after" {
                std::fs::write(project.join("release"), "go").unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while !std::fs::read_to_string(&task.paths.stderr)
                    .unwrap()
                    .contains("stderr after restart")
                {
                    assert!(
                        Instant::now() < deadline,
                        "fixture stopped writing after restart"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let reply = exchange_with_actor(
                json!({"name": "bash_status", "arguments": {"taskId": task_id}, "preset": "worker"}),
                identity.clone(), ctx.clone(), &Arc::new(DispatchPathMetrics::new()),
                |request, ctx| crate::commands::bash_status::handle(&request, ctx),
            ).await;
            let reply: Value = serde_json::from_slice(&reply.body).unwrap();
            assert!(reply.get("structuredContent").is_none(), "{reply}");
            // Piped status text deliberately hides running previews to avoid
            // encouraging polling. AFT's native response still retains them.
            assert_eq!(
                reply["content"][0]["text"],
                format!("Task {task_id}: running\nTo wait for it, call bash_watch; don't poll.")
            );
            // Range reads are native protocol fields, not tool-provider
            // catalog arguments. Verify that cursors acquired by the old
            // process can resume exactly at the new bytes after adoption.
            let request: crate::protocol::RawRequest = serde_json::from_value(json!({
                "id": "runner-resumed-output", "command": "bash_status", "session_id": "runner-restore",
                "params": { "task_id": task_id, "output_offset": offsets[0], "stderr_offset": offsets[1] },
            })).unwrap();
            let resumed = crate::commands::bash_status::handle(&request, &ctx);
            assert!(resumed.success, "{:?}", resumed.data);
            assert_eq!(resumed.data["status"], "running");
            for stream in ["stdout", "stderr"] {
                assert!(
                    resumed.data["output_preview"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("{stream} {phase} restart")),
                    "{:?}",
                    resumed.data
                );
            }
            for (index, (stream, chunk, cursor)) in [
                ("stdout", "output_chunk_base64", "output_next_offset"),
                ("stderr", "stderr_chunk_base64", "stderr_next_offset"),
            ]
            .into_iter()
            .enumerate()
            {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(resumed.data[chunk].as_str().unwrap())
                    .unwrap();
                assert_eq!(bytes, format!("{stream} {phase} restart\n").as_bytes());
                let next = resumed.data[cursor].as_u64().unwrap();
                assert_eq!(next, offsets[index] + bytes.len() as u64);
                if phase == "before" {
                    assert_eq!(resumed.data[chunk], initial[chunk]);
                    assert_eq!(resumed.data[cursor], initial[cursor]);
                }
                offsets[index] = next;
            }
        }
        std::fs::write(project.join("finish"), "go").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while read_exit_marker(&task.paths).unwrap().is_none() {
            assert!(Instant::now() < deadline, "fixture did not complete");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let reply = exchange_with_actor(
            json!({"name": "bash_status", "arguments": {"taskId": task_id}, "preset": "worker"}),
            identity,
            ctx.clone(),
            &Arc::new(DispatchPathMetrics::new()),
            |request, ctx| crate::commands::bash_status::handle(&request, ctx),
        )
        .await;
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(reply.get("structuredContent").is_none(), "{reply}");
        let request = serde_json::from_value(json!({
            "id": "runner-completed-output", "command": "bash_status", "session_id": "runner-restore",
            "params": {"task_id": task_id},
        })).unwrap();
        let completed = crate::commands::bash_status::handle(&request, &ctx);
        assert!(completed.success, "{:?}", completed.data);
        assert_eq!(completed.data["status"], "completed");
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("Task {task_id}: completed (exit 0)")),
            "{text}"
        );
        for stream in ["stdout", "stderr"] {
            for phase in ["before", "after"] {
                let expected = format!("{stream} {phase} restart");
                assert!(
                    completed.data["output_preview"]
                        .as_str()
                        .unwrap()
                        .contains(&expected),
                    "{reply}"
                );
                assert!(text.contains(&expected), "{text}");
            }
        }
        ctx.bash_background().detach();
    }

    #[test]
    fn v1_standard_edit_grammar_does_not_register_or_change_plugin_hashline_bindings() {
        let (_dir, root) = test_support::test_root("v1-edit-grammar");
        let arguments =
            json!({"filePath": "file.rs", "edits": [{"oldString":"old", "newString":"new"}]});
        for session in ["session", crate::protocol::DEFAULT_SESSION_ID] {
            for before in [false, true] {
                let ctx = test_support::test_ctx();
                ctx.update_config(|config| config.hashline_enabled = true);
                let registration = || {
                    ctx.hashline_bindings().register(
                        root.as_path(),
                        session,
                        crate::hashline::integration::RegistrationRequest {
                            configured_enabled: true,
                            edit_slot_survives: true,
                            read_slot_survives: true,
                        },
                    )
                };
                if before {
                    registration();
                }
                let call_context = ToolCallContext {
                    project_root: root.as_path().into(),
                    session_id: Some(session.into()),
                    request_id: "standard-edit".into(),
                    diagnostics_on_edit: false,
                    preview: false,
                    edit_slot_survives: None,
                    report_registration_downgrade: false,
                    standard_edit_grammar: true,
                    head_catalog_key: None,
                    disabled_tools: Some(Arc::default()),
                    worker_session: false,
                    host_tool_names: None,
                };
                let result = prepare_tool_call(
                    "edit",
                    arguments.clone(),
                    &crate::subc_format::FormatContext::default(),
                    &call_context,
                    &ctx,
                    None,
                )
                .unwrap();
                assert_eq!(result.request().command, "batch");
                assert_eq!(result.request().params["edits"][0]["match"], "old");
                assert_eq!(result.request().params["edits"][0]["replacement"], "new");
                registration();
                let capture = ctx.hashline_bindings().capture(root.as_path(), session);
                assert!(crate::hashline::integration::effective_for_capture(
                    capture.as_ref()
                ));
                let mut legacy_context = call_context.clone();
                legacy_context.standard_edit_grammar = false;
                assert!(
                    prepare_tool_call(
                        "edit",
                        arguments.clone(),
                        &crate::subc_format::FormatContext::default(),
                        &legacy_context,
                        &ctx,
                        None
                    )
                    .is_err(),
                    "legacy hashline binding unexpectedly accepts standard edits"
                );
                let capture = ctx.hashline_bindings().capture(root.as_path(), session);
                assert!(crate::hashline::integration::effective_for_capture(
                    capture.as_ref()
                ));
            }
        }
    }

    /// A v1 route for `root` bound under a head scope, as Broca opens one for a
    /// runner head: with the runner's authenticated principal, so the head's
    /// catalog can record its edit mode under the route's key. The scope is
    /// owned by Prefrontal's current module id: every writable aft.db open
    /// moves rows saved under the retired `prefrontal-core` owner to it, so a
    /// route stamped with the old owner would not find its own record after a
    /// restart.
    fn head_route(root: &ProjectRootId, session: &str) -> RouteIdentity {
        let owner = crate::access_policy::prefrontal::MODULE_ID;
        let scope = serde_json::from_value(json!({"owner": {"kind": "reserved", "module_id": owner}, "ref": "head-scope", "scope_epoch": 1, "kind": "head", "owner_authorized": true})).unwrap();
        RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: root.clone(),
            project_root: root.as_path().into(),
            harness: "runner".into(),
            session: session.into(),
            role: RouteRole::ToolProviderV1,
            trust: BindTrust::FirstParty,
            spawn_principal: AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 41,
                route_epoch: 1,
                project_root: root.as_path().into(),
                harness: "runner".into(),
                session_id: session.into(),
                principal_id: Some("reserved:broca".into()),
            },
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::new(vec![]),
            scope: Some(scope),
            run_scope: std::sync::OnceLock::new(),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }))
    }

    /// Old head catalog spellings and arguments their schemas admit.
    fn renamed_head_tools() -> Vec<(&'static str, &'static str, Value)> {
        let renamed: Vec<_> = METADATA
            .iter()
            .filter_map(|(bare, _)| Some((*bare, legacy_head_tool_alias(bare)?)))
            .collect();
        let arguments = |bare: &str| match bare {
            "callgraph" => json!({"op": "callers", "path": "a.rs", "symbol": "f"}),
            "outline" => json!({"target": "a.rs"}),
            "safety" => json!({"op": "list"}),
            "search" => json!({"query": "f"}),
            "zoom" => json!({"batch": [{"target": "a.rs", "symbols": "f"}]}),
            "ast_search" => json!({"pattern": "f()", "lang": "rust"}),
            "ast_replace" => json!({"pattern": "f()", "rewrite": "g()", "lang": "rust"}),
            "delete" => json!({"files": ["a.rs"]}),
            "move" => json!({"path": "a.rs", "destination": "b.rs"}),
            _ => json!({}),
        };
        renamed
            .into_iter()
            .map(|(bare, plugin)| (bare, plugin, arguments(bare)))
            .collect()
    }

    /// Older head catalogs' names and pins still reach the same native
    /// commands. An unconfined worker using a head alias is still refused.
    #[test]
    fn every_runner_head_name_admits_and_translates_as_its_catalog_tool() {
        let (_dir, root) = test_support::test_root("runner-head-names");
        let ctx = test_support::test_ctx();
        let renamed = renamed_head_tools();
        assert_eq!(
            renamed
                .iter()
                .map(|(_, plugin, _)| *plugin)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([
                "aft_callgraph",
                "aft_conflicts",
                "aft_delete",
                "aft_inspect",
                "aft_move",
                "aft_outline",
                "aft_safety",
                "aft_search",
                "aft_zoom",
                "ast_grep_replace",
                "ast_grep_search",
            ])
        );
        let call_context = ToolCallContext {
            project_root: root.as_path().into(),
            session_id: Some("session".into()),
            request_id: "runner-head-name".into(),
            diagnostics_on_edit: false,
            preview: false,
            edit_slot_survives: None,
            report_registration_downgrade: false,
            standard_edit_grammar: true,
            head_catalog_key: None,
            disabled_tools: Some(Arc::default()),
            worker_session: false,
            host_tool_names: None,
        };
        let command = |name: &str, arguments: &Value| {
            prepare_tool_call(
                name,
                arguments.clone(),
                &crate::subc_format::FormatContext::default(),
                &call_context,
                &ctx,
                None,
            )
            .map(|prepared| prepared.into_parts().0.command)
            .map_err(|_| ())
        };
        for (bare, plugin, arguments) in renamed {
            let served = &served_tools(CatalogPreset::Head)
                .iter()
                .find(|tool| tool.catalog.name == bare)
                .unwrap()
                .catalog;
            let mut call: cortexkit_role_tool_provider::call::ToolCallRequest =
                serde_json::from_value(json!({"name": plugin, "arguments": arguments})).unwrap();
            call.preset = Some("head".into());
            call.schema_pin = Some(
                SchemaPin::new(plugin, &served.schema_digest, served.semantics)
                    .encode()
                    .unwrap(),
            );
            let mut worker_call = call.clone();
            route_head_call_name(&mut call, Some(ScopeKind::Head));
            assert_eq!(call.name, bare);
            assert_eq!(
                SchemaPin::parse(call.schema_pin.as_deref().unwrap())
                    .unwrap()
                    .tool,
                bare
            );
            admit(&call, Some(ScopeKind::Head), &[], true, "session", true)
                .unwrap_or_else(|error| panic!("{plugin}: {error:?}"));
            assert_eq!(
                command(&call.name, &arguments),
                command(bare, &arguments),
                "{plugin}"
            );
            assert!(command(&call.name, &arguments).is_ok(), "{plugin}");
            worker_call.preset = Some("worker".into());
            route_head_call_name(&mut worker_call, Some(ScopeKind::Head));
            assert_eq!(worker_call.name, plugin);
            assert_eq!(
                admit(
                    &worker_call,
                    Some(ScopeKind::Head),
                    &[],
                    true,
                    "session",
                    true
                )
                .unwrap_err()
                .code,
                errors::UNKNOWN_TOOL,
                "{plugin}"
            );
        }
    }

    /// On a v1 route, a head's call by a runner-head name reaches the same
    /// native command as its catalog name. (Inspect and delete answer through
    /// their own deferred handlers, so the unit test above covers them.)
    #[tokio::test]
    async fn runner_head_names_route_on_a_v1_route() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for (bare, plugin, arguments) in renamed_head_tools() {
            if matches!(bare, "inspect" | "delete") {
                continue;
            }
            let mut outcomes = Vec::new();
            for name in [bare, plugin] {
                LAST_DISPATCH.lock().unwrap().take();
                let reply = exchange(
                    json!({"op": "tool.call", "preset": "head", "name": name, "arguments": arguments}),
                    RouteRole::ToolProviderV1,
                    "runner-head-names",
                    vec![],
                )
                .await;
                let text = String::from_utf8_lossy(&reply.body).to_string();
                assert_eq!(reply.header.ty, FrameType::Response, "{name}: {text}");
                assert!(!text.contains(errors::UNKNOWN_TOOL), "{name}: {text}");
                // A call the command core answers without dispatching (an
                // argument it refuses) is compared by its reply instead.
                let outcome = match LAST_DISPATCH.lock().unwrap().take() {
                    Some(dispatch) => dispatch["command"].clone(),
                    None => json!({"reply": text}),
                };
                outcomes.push(outcome);
            }
            assert_eq!(outcomes[0], outcomes[1], "{plugin}");
        }
    }

    #[tokio::test]
    async fn reply_catalog_diff_refusal_uses_the_served_name() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for (role, preset, name, zoom) in [
            (RouteRole::ToolProviderV1, Some("head"), "aft_zoom", "zoom"),
            (RouteRole::Legacy, None, "zoom", "aft_zoom"),
            (RouteRole::ToolProviderV1, Some("worker"), "zoom", "zoom"),
        ] {
            let mut call = json!({"name": name, "arguments": {
                "batch": [{"target": "pr://example/project/42/diff/src/lib.rs", "symbols": "1"}]
            }});
            if let Some(preset) = preset {
                call["preset"] = json!(preset);
            } else {
                call["worker_session"] = json!(true);
            }
            let (_dir, root) = test_support::test_root("reply-catalog-diff-refusal");
            let mut identity = test_support::route_identity(&root, "reply-catalog-diff-refusal");
            Arc::get_mut(&mut identity.0).unwrap().role = role;
            let reply = exchange_with_actor(
                call,
                identity,
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |req, ctx| crate::commands::zoom::handle_zoom(&req, ctx),
            )
            .await;
            let body = String::from_utf8_lossy(&reply.body);
            assert!(
                body.contains(&format!(
                    "Use read for diffs; {zoom} does not support diff links"
                )),
                "{role:?} {preset:?}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn reply_availability_keeps_simultaneous_chats_on_one_actor_separate() {
        let (_dir, root) = test_support::test_root("reply-availability");
        let ctx = test_support::test_ctx();
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx));
        let make_route = |session| {
            let mut identity = test_support::route_identity(&root, session);
            Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
            identity
        };
        let routes = HashMap::from([
            (route_key(41, 1), make_route("with-read")),
            (route_key(42, 1), make_route("without-read")),
        ]);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let mut body = json!({"name":"zoom", "preset":"head", "arguments": {
            "batch": [{"target":"pr://example/project/42/diff/src/lib.rs", "symbols":"1"}]
        }});
        let exchange = |channel, body: &Value| {
            let decoded = DecodedFrame {
                parsed_body: Default::default(),
                confinement: None,
                launch_restore: None,
                codemode_policies: None,
                frame: Frame::build(
                    FrameType::Request,
                    control_flags(),
                    channel,
                    1,
                    7,
                    serde_json::to_vec(body).unwrap(),
                )
                .unwrap(),
                phase_trace: PhaseTrace::new(std::time::Instant::now()),
            };
            exchange_decoded_with_actor(decoded, &routes, &executor, &metrics, |req, ctx| {
                crate::commands::zoom::handle_zoom(&req, ctx)
            })
        };
        let offered = exchange(41, &body);
        body["tools_not_offered"] = json!(["read", "zoom"]);
        let (offered, hidden) = tokio::join!(offered, exchange(42, &body));
        let text = |reply: WriterFrame| {
            let value: Value = serde_json::from_slice(reply.body()).unwrap();
            value["content"][0]["text"].as_str().unwrap().to_owned()
        };
        assert!(text(offered).contains("Use read for diffs; zoom does not support diff links"));
        let hidden = text(hidden);
        assert!(hidden.contains("does not support diff links"), "{hidden}");
        assert!(!hidden.contains("Use read for diffs"), "{hidden}");
        body["tools_not_offered"] = json!(["read", 7]);
        assert!(text(exchange(42, &body).await).contains("Use read for diffs"));
    }

    #[tokio::test]
    async fn plugin_completion_ack_tool_call_owns_tasks_and_stays_out_of_catalog() {
        use crate::bash_background::persistence::{
            create_task_layout, read_task_at, write_task_at, PersistedTask,
        };
        use crate::bash_background::{BgTaskStatus, TaskIdentity};

        let _guard = EXCHANGE_LOCK.lock().await;
        for plugin_harness in ["opencode", "pi"] {
            let principal = "direct";
            let (dir, root) = test_support::test_root("plugin-native-completion-ack");
            let ctx = test_support::test_ctx();
            let mut identity = test_support::route_identity_with_harness(
                &root,
                "ack-session",
                BindTrust::FirstParty,
                plugin_harness,
            );
            let data = Arc::get_mut(&mut identity.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            data.scope = Some(stamp("head"));
            if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                &mut data.spawn_principal
            {
                *principal_id = Some(principal.into());
            }
            let storage = dir.path().join("tasks");
            let mut saved = Vec::new();
            for (task_id, session, task_principal, harness) in [
                (
                    "bash-0000000000000001",
                    "ack-session",
                    principal,
                    plugin_harness,
                ),
                (
                    "bash-0000000000000002",
                    "foreign-session",
                    principal,
                    plugin_harness,
                ),
                (
                    "bash-0000000000000003",
                    "ack-session",
                    "reserved:broca",
                    plugin_harness,
                ),
                (
                    "bash-0000000000000004",
                    "ack-session",
                    principal,
                    if plugin_harness == "pi" {
                        "opencode"
                    } else {
                        "pi"
                    },
                ),
            ] {
                let task = create_task_layout(&storage, session, task_id).unwrap();
                let mut metadata = PersistedTask::starting(
                    task_id.into(),
                    session.into(),
                    "echo ack".into(),
                    root.as_path().into(),
                    Some(root.as_path().into()),
                    None,
                    true,
                    false,
                );
                metadata.launching_identity = Some(TaskIdentity {
                    principal: Some(task_principal.into()),
                    harness: harness.into(),
                    session: session.into(),
                });
                metadata.harness = Some(harness.into());
                metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
                write_task_at(&task, &metadata).unwrap();
                ctx.bash_background()
                    .replay_session(&storage, session)
                    .unwrap();
                saved.push(task);
            }
            let metrics = Arc::new(DispatchPathMetrics::new());
            for preset in ["head", "worker", "reader"] {
                let reply = exchange_with_actor(
                    json!({"op":"tool.catalog", "preset":preset}),
                    identity.clone(),
                    ctx.clone(),
                    &metrics,
                    |_, _| panic!("catalog must not dispatch"),
                )
                .await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                let tools = body["tools"].as_array().expect("catalog tools");
                assert!(!tools
                    .iter()
                    .any(|tool| tool["name"] == "bash_ack_completions"));
            }
            let reply = exchange_with_actor(
                json!({"op":"tool.call", "name":"bash_ack_completions", "arguments":{
                    "session_id":"foreign-session",
                    "task_ids":["bash-0000000000000001", "bash-0000000000000002", "bash-0000000000000003", "bash-0000000000000004", "bash-0000000000000099"]
                }}),
                identity.clone(), ctx.clone(), &metrics,
                |request, ctx| {
                    assert_eq!(request.command, "bash_ack_completions");
                    assert_eq!(request.session(), "ack-session");
                    let response = crate::commands::bash_drain_completions::handle_ack(&request, ctx);
                    assert_eq!(response.data["acked_task_ids"], json!(["bash-0000000000000001"]));
                    assert_eq!(response.data["ignored_task_ids"], json!(["bash-0000000000000002", "bash-0000000000000003", "bash-0000000000000004", "bash-0000000000000099"]));
                    response
                },
            ).await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{body}");
            assert_eq!(body["isError"], false, "{body}");
            for (index, task) in saved.iter().enumerate() {
                assert_eq!(read_task_at(task).unwrap().completion_delivered, index == 0);
            }
            assert!(admit(
                &serde_json::from_value(
                    json!({"name":"bash_ack_completions", "arguments":{"task_ids":[]}})
                )
                .unwrap(),
                None,
                &[],
                true,
                "ack-session",
                false
            )
            .is_err());
            ctx.bash_background().detach();
        }
    }

    #[tokio::test]
    async fn runner_completion_ack_tool_call_is_refused_before_dispatch() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for (principal, harness) in [
            ("reserved:thalamus-harness", "opencode"),
            ("reserved:thalamus-harness", "pi"),
            ("reserved:broca", "broca"),
            ("direct", "runner"),
        ] {
            let (_dir, root) = test_support::test_root("runner-ack-refused");
            let mut identity = test_support::route_identity_with_harness(
                &root,
                "ack-session",
                BindTrust::FirstParty,
                harness,
            );
            let data = Arc::get_mut(&mut identity.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                &mut data.spawn_principal
            {
                *principal_id = Some(principal.into());
            }
            let reply = exchange_with_actor(
                json!({"op":"tool.call","name":"bash_ack_completions","arguments":{"task_ids":[]}}),
                identity,
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |_, _| panic!("runner ack must not reach the native handler"),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error);
            assert_eq!(body["code"], "completion_ack_unsupported");
        }
    }

    /// A context for `root` with hashline edit mode on and its aft.db in
    /// `storage`. A second context made the same way stands for AFT after a
    /// restart: it shares nothing with the first but the database file.
    fn runner_head_ctx(root: &ProjectRootId, storage: &std::path::Path) -> Arc<AppContext> {
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.as_path().into());
        config.storage_dir = Some(storage.into());
        config.hashline_enabled = true;
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            config,
        ));
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.join("aft.db")).unwrap(),
        )));
        ctx
    }

    /// Runs the native `read` and hashline edit a runner head's calls reach,
    /// and records every dispatched command in `LAST_DISPATCH`; any other
    /// command is answered without running.
    fn read_and_edit(request: RawRequest, ctx: &AppContext) -> Response {
        *LAST_DISPATCH.lock().unwrap() = Some(json!({"command": request.command}));
        match request.command.as_str() {
            "read" => crate::commands::read::handle_read(&request, ctx),
            "hashline_edit" => crate::commands::hashline::handle_edit(&request, ctx),
            _ => Response::success(request.id, json!({})),
        }
    }

    fn runner_head_fetch(model: &str) -> Value {
        json!({"op": "tool.catalog", "preset": "head", "params": {"model": {"provider": "example", "model": model}}})
    }

    /// The `edit` tool of a catalog reply.
    fn served_edit(reply: &WriterFrame) -> Value {
        let answer: Value = serde_json::from_slice(&reply.body).unwrap();
        answer["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{answer}"))
            .iter()
            .find(|tool| tool["name"] == "edit")
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// Read `a.rs` as the runner head on `identity`, and return the hashline
    /// header (`[path#TAG]`) the read minted, or `None` for an untagged read.
    async fn head_read_tag(
        identity: &RouteIdentity,
        ctx: &Arc<AppContext>,
        metrics: &Arc<DispatchPathMetrics>,
    ) -> Option<String> {
        let reply = exchange_with_actor(
            json!({"op": "tool.call", "preset": "head", "name": "read", "arguments": {"path": "a.rs"}}),
            identity.clone(),
            ctx.clone(),
            metrics,
            read_and_edit,
        )
        .await;
        let text = String::from_utf8_lossy(&reply.body).to_string();
        assert_eq!(reply.header.ty, FrameType::Response, "{text}");
        assert!(text.contains("one"), "{text}");
        // Shown only when a test fails, to tell an untagged read from a
        // header this helper could not find.
        eprintln!("read reply: {text}");
        let tag_at = text.find("a.rs#")?;
        let start = text[..tag_at].rfind('[')?;
        let end = tag_at + text[tag_at..].find(']')? + 1;
        Some(text[start..end].to_string())
    }

    /// Send a hashline patch that replaces line 1 of `a.rs` under `header`
    /// (`[path#TAG]`), and return the file's content afterwards.
    async fn head_patch(
        identity: &RouteIdentity,
        ctx: &Arc<AppContext>,
        metrics: &Arc<DispatchPathMetrics>,
        root: &ProjectRootId,
        header: &str,
    ) -> String {
        LAST_DISPATCH.lock().unwrap().take();
        let patch = format!("{header}\nPUT 1:\n+changed\n");
        let reply = exchange_with_actor(
            json!({"op": "tool.call", "preset": "head", "name": "edit", "arguments": {"patch": patch}}),
            identity.clone(),
            ctx.clone(),
            metrics,
            read_and_edit,
        )
        .await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        std::fs::read_to_string(root.as_path().join("a.rs")).unwrap()
    }

    /// After a hashline catalog, AFT restarts: a fresh context on the same
    /// aft.db, with no binding and no catalog refetch. The head's `read` still
    /// mints a tag and its hashline patch still applies.
    #[tokio::test]
    async fn a_runner_heads_hashline_mode_survives_an_aft_restart() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_dir, root) = test_support::test_root("runner-head-restart");
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
        let identity = head_route(&root, "restarted-head");
        let metrics = Arc::new(DispatchPathMetrics::new());
        {
            let ctx = runner_head_ctx(&root, storage.path());
            let reply = exchange_with_actor(
                runner_head_fetch("claude-opus-5-5"),
                identity.clone(),
                ctx,
                &metrics,
                read_and_edit,
            )
            .await;
            assert_eq!(
                served_edit(&reply)["input_schema"]["required"],
                json!(["patch"])
            );
        }
        let ctx = runner_head_ctx(&root, storage.path());
        assert!(ctx.hashline_bindings().is_empty());
        let tag = head_read_tag(&identity, &ctx, &metrics)
            .await
            .expect("the first read after a restart mints a tag");
        assert_eq!(
            head_patch(&identity, &ctx, &metrics, &root, &tag).await,
            "changed\ntwo\n"
        );
    }

    /// Closing the session's last route tears its hashline binding down (see
    /// `teardown_installed_route`); Broca reopens the route without fetching
    /// the catalog again. The reopened route's `read` mints a tag again and
    /// its hashline patch applies.
    #[tokio::test]
    async fn a_runner_heads_hashline_mode_survives_a_route_close_and_reopen() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_dir, root) = test_support::test_root("runner-head-reopen");
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
        let session = "reopened-head";
        let ctx = runner_head_ctx(&root, storage.path());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let route = head_route(&root, session);
        exchange_with_actor(
            runner_head_fetch("claude-opus-5-5"),
            route.clone(),
            ctx.clone(),
            &metrics,
            read_and_edit,
        )
        .await;
        assert!(head_read_tag(&route, &ctx, &metrics).await.is_some());
        drop(route);
        assert!(ctx.hashline_bindings().teardown(root.as_path(), session));
        let reopened = head_route(&root, session);
        let tag = head_read_tag(&reopened, &ctx, &metrics)
            .await
            .expect("the reopened route's read mints a tag");
        assert_eq!(
            head_patch(&reopened, &ctx, &metrics, &root, &tag).await,
            "changed\ntwo\n"
        );
    }

    /// A catalog fetched without the hashline arm after a hashline one (here,
    /// for a GPT model, which is served no `edit`) records the standard mode:
    /// the binding is turned off, `read` mints no tag, and a hashline patch is
    /// refused, also after a restart.
    #[tokio::test]
    async fn a_catalog_without_hashline_after_a_hashline_one_turns_the_mode_off() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_dir, root) = test_support::test_root("runner-head-mode-off");
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
        let session = "switched-head";
        let identity = head_route(&root, session);
        let ctx = runner_head_ctx(&root, storage.path());
        let metrics = Arc::new(DispatchPathMetrics::new());
        for model in ["claude-opus-5-5", "gpt-5.5"] {
            exchange_with_actor(
                runner_head_fetch(model),
                identity.clone(),
                ctx.clone(),
                &metrics,
                read_and_edit,
            )
            .await;
        }
        assert!(!ctx
            .hashline_bindings()
            .peek(root.as_path(), session)
            .unwrap()
            .effective());
        for ctx in [ctx, runner_head_ctx(&root, storage.path())] {
            assert_eq!(head_read_tag(&identity, &ctx, &metrics).await, None);
            assert_eq!(
                head_patch(&identity, &ctx, &metrics, &root, "[a.rs#ABCD]").await,
                "one\ntwo\n"
            );
            assert_eq!(
                *LAST_DISPATCH.lock().unwrap(),
                None,
                "the patch reached dispatch"
            );
        }
    }

    /// A runner head whose catalog recorded no edit mode (one fetched before
    /// modes were recorded, or never fetched) keeps the standard grammar:
    /// `read` mints no tag, a hashline patch is refused before dispatch, and a
    /// standard edit is dispatched as one.
    #[tokio::test]
    async fn a_runner_head_with_no_recorded_mode_uses_the_standard_grammar() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_dir, root) = test_support::test_root("runner-head-no-record");
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
        let identity = head_route(&root, "unrecorded-head");
        let ctx = runner_head_ctx(&root, storage.path());
        let metrics = Arc::new(DispatchPathMetrics::new());
        assert_eq!(head_read_tag(&identity, &ctx, &metrics).await, None);
        assert_eq!(
            head_patch(&identity, &ctx, &metrics, &root, "[a.rs#ABCD]").await,
            "one\ntwo\n"
        );
        assert_eq!(
            *LAST_DISPATCH.lock().unwrap(),
            None,
            "the patch reached dispatch"
        );
        let reply = exchange_with_actor(
            json!({"op": "tool.call", "preset": "head", "name": "edit", "arguments": {"path": "a.rs", "edits": [{"oldString": "one", "newString": "uno"}]}}),
            identity,
            ctx.clone(),
            &metrics,
            read_and_edit,
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let dispatched = LAST_DISPATCH
            .lock()
            .unwrap()
            .take()
            .expect("a standard edit is dispatched");
        assert_ne!(dispatched["command"], "hashline_edit");
        assert!(ctx.hashline_bindings().is_empty());
    }

    #[tokio::test]
    async fn catalog_bypasses_reads_configure_warmup_and_cold_builds() {
        let watchdog = Duration::from_secs(30);
        let (_dir, root) = test_support::test_root("catalog-pure-read");
        let (_heavy_dir, heavy_root) = test_support::test_root("catalog-cold-build");
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 6,
            read_cap: 1,
            actor_cap: 3,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        assert!(executor.register_actor(heavy_root.clone(), test_support::test_ctx()));
        let (heavy_started, started) = std::sync::mpsc::channel();
        let (release_heavy, heavy_release) = std::sync::mpsc::channel();
        let heavy = executor.submit_async(
            heavy_root,
            Lane::HeavyInit,
            "held-cold-build".into(),
            Box::new(move |_| {
                heavy_started.send(()).unwrap();
                let _ = heavy_release.recv();
                Response::success("heavy", json!({}))
            }),
        );
        started.recv_timeout(watchdog).expect("cold build started");
        let (tail_started, started) = std::sync::mpsc::channel();
        let (release_tail, tail_release) = std::sync::mpsc::channel();
        let tail = executor.submit_maintenance_async(
            root.clone(),
            Lane::MaintenanceCommit,
            "held-configure-warmup".into(),
            Box::new(move |_| {
                tail_started.send(()).unwrap();
                let _ = tail_release.recv();
                Response::success("tail", json!({}))
            }),
        );
        started
            .recv_timeout(watchdog)
            .expect("configure warmup started");
        let (read_started, started) = std::sync::mpsc::channel();
        let (release_read, read_release) = std::sync::mpsc::channel();
        let read = executor.submit_async(
            root.clone(),
            Lane::PureRead,
            "held-read".into(),
            Box::new(move |_| {
                read_started.send(()).unwrap();
                read_release.recv().unwrap();
                Response::success("read", json!({}))
            }),
        );
        started.recv_timeout(watchdog).expect("pure read started");
        let (writer, mut replies) = mpsc::channel(8);
        let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
        // None of the holders is released until the real response arrives.
        // The watchdog only breaks a hang; it is not a catalog latency bound.
        let reply = tokio::time::timeout(watchdog, async {
            submit_provider_read(
                &writer,
                &frame,
                test_support::route_identity(&root, "catalog-session"),
                &executor,
                &Arc::default(),
                &Arc::new(DispatchPathMetrics::new()),
                "tool.catalog",
                json!({}),
                PhaseTrace::new(Instant::now()),
                test_support::test_request_meta(),
            )
            .await
            .unwrap();
            replies.recv().await
        })
        .await;
        let warmup_still_pending = ctx.database_runtime_pending("write");
        if reply.is_err() {
            eprintln!(
                "catalog timeout: dispatch={:?} running={:?}",
                executor.try_dispatch_liveness_snapshot(),
                executor.try_take_long_running_interactive_jobs(Duration::ZERO)
            );
        }
        // Release held work even on failure, so a regression cannot hang teardown.
        release_read.send(()).unwrap();
        release_tail.send(()).unwrap();
        release_heavy.send(()).unwrap();
        assert!(read.await.unwrap().success);
        assert!(tail.await.unwrap().success);
        assert!(heavy.await.unwrap().success);
        let reply = reply
            .expect("catalog must answer while index and warmup remain held")
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response);
        let trace = reply
            .tool_response_trace
            .expect("tool.catalog replies must carry response timing");
        let now = Instant::now();
        let completed = trace
            .finish(now, now, now, reply.frame.body.len(), None)
            .expect("tool.catalog trace must have executor and writer timings");
        assert_eq!(completed.session.id(), "catalog-session");
        assert!(warmup_still_pending);
        assert_eq!(executor.heavy_permits(), 1);
    }

    /// Sends `body` through the ledger edge, the frame loop's first stop for a
    /// request on a bound route, over a route with a real `aft.db`. `None`
    /// means the edge left the request to the ordinary tool-call handler.
    async fn custody_exchange(
        body: Value,
        role: RouteRole,
        scope: Option<subc_protocol::scope::ScopeStamp>,
    ) -> Option<WriterFrame> {
        let (dir, root) = test_support::test_root("custody-ops");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let mut identity = test_support::route_identity(&root, "session");
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.role = role;
        data.scope = scope;
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root, ctx));
        let routes = HashMap::from([(route_key(41, 1), identity)]);
        let (edge, _ready) = LedgerEdge::new();
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                7,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let (writer, mut replies) = mpsc::channel(8);
        edge.defer(
            decoded,
            &routes,
            &executor,
            &writer,
            &Arc::new(DispatchPathMetrics::new()),
        )
        .ok()?;
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.corr, 7);
        Some(reply)
    }

    #[tokio::test]
    async fn unscoped_v1_route_runs_plain_calls_and_serves_custody_ops() {
        // A route the daemon stamped with no scope may run plain calls; the
        // conformance suite runs its plain cases on such a route. The custody
        // ops are served on it too: a withdraw there looks up the record keyed
        // on the route's own principal (the principal that raised the call),
        // and late results go to the route's principal as custodian.
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let reply = exchange_with_scope(
            json!({"name":"grep", "arguments":{"pattern":"x"}}),
            RouteRole::ToolProviderV1,
            "session",
            vec![],
            None,
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
        let withdraw = custody_exchange(
            json!({"name":"tool.withdraw", "arguments":{"call_key":"key"}}),
            RouteRole::ToolProviderV1,
            None,
        )
        .await
        .expect("v1 routes serve tool.withdraw");
        assert_eq!(withdraw.header.ty, FrameType::Response);
        assert_eq!(
            serde_json::from_slice::<Value>(&withdraw.body).unwrap(),
            json!({"answer": "unknown_call"})
        );
        let page = custody_exchange(
            json!({"name":"late_results", "arguments":{"since":null}}),
            RouteRole::ToolProviderV1,
            None,
        )
        .await
        .expect("v1 routes serve late_results");
        assert_eq!(page.header.ty, FrameType::Response);
        let page: Value = serde_json::from_slice(&page.body).unwrap();
        assert_eq!(page["entries"], json!([]));
        assert_eq!(page["more"], false);
        assert_eq!(
            page["cursor"],
            json!({"provider_incarnation": crate::db::call_ledger::provider_incarnation(), "seq": 0})
        );
        let malformed = custody_exchange(
            json!({"name":"late_results.ack", "arguments":{"through":"cursor"}}),
            RouteRole::ToolProviderV1,
            None,
        )
        .await
        .expect("v1 routes serve late_results.ack");
        let error = error_body(&malformed);
        assert_eq!(error.code, "invalid_request");
        assert_eq!(error.detail.unwrap()["field"], "arguments");
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn runner_late_results_are_slim_but_the_ledger_stays_complete() {
        use crate::db::call_ledger::{self as ledger, Key, RecordedFrame, ScopeIdentity, State};
        for principal in ["reserved:broca", "reserved:thalamus-harness"] {
            for tool_result_body in [false, true] {
                let (dir, root) = test_support::test_root("runner-late-results");
                let db = Arc::new(crate::db::DbMutex::new(
                    crate::db::open(&dir.path().join("aft.db")).unwrap(),
                ));
                let result = ToolCallResult {
                    text: "Edited fixture.rs".into(),
                    response: Response::success(
                        "edit-id",
                        json!({
                            "metadata": {"diff": "--- a/fixture.rs\n+++ b/fixture.rs\n-old\n+new\n"},
                            "path": "fixture.rs",
                            "output": "internal output", "output_preview": "internal output",
                        }),
                    ),
                };
                let mut native = build_tool_response_frame(
                    PROTOCOL_VERSION,
                    route_key(41, 1),
                    7,
                    control_flags(),
                    &result,
                    wire::ToolResponsePolicy::for_retention(),
                )
                .unwrap();
                let legacy = RecordedFrame {
                    ty: FrameType::Response,
                    body: native.frame.body.clone(),
                };
                let source = native.tool_result_source_for_retention().unwrap().unwrap();
                let full = project_held_ledger_result(&legacy, Some(&source), true)
                    .unwrap()
                    .body;
                let held =
                    consent::held_frame(PROTOCOL_VERSION, route_key(41, 1), 7, control_flags())
                        .unwrap();
                let held_body: Value = serde_json::from_slice(&held.body).unwrap();
                assert_eq!(held_body["held"]["reason"], "consent");
                assert_eq!(held_body["content"][0]["text"], "");
                assert!(
                    held_body.get("structuredContent").is_none()
                        && held_body.get("isError").is_none()
                );
                let key = Key {
                    carrier: principal.into(),
                    call_key: "late-edit".into(),
                };
                let scope = ScopeIdentity {
                    owner: principal.into(),
                    scope_ref: "work".into(),
                    scope_epoch: 1,
                };
                {
                    let conn = db.lock().unwrap();
                    ledger::admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted)
                        .unwrap();
                    assert!(ledger::hold_permission(&conn, &key, &held.body, true).unwrap());
                    assert!(ledger::record_running_update(
                        &conn,
                        &key,
                        "approval",
                        ledger::now_ms()
                    )
                    .unwrap());
                    assert!(ledger::transition(
                        &conn,
                        &key,
                        State::Prepared,
                        State::DispatchStarted
                    )
                    .unwrap());
                    ledger::settle_with_tool_result_source(
                        &conn,
                        &key,
                        &RecordedFrame {
                            ty: FrameType::Response,
                            body: full.clone(),
                        },
                        "ok",
                        None,
                        ledger::now_ms(),
                        Some(&source),
                    )
                    .unwrap();
                }
                let ctx = test_support::test_ctx();
                ctx.set_db(db.clone());
                let executor = Arc::new(Executor::new());
                assert!(executor.register_actor(root.clone(), ctx.clone()));
                let mut identity = test_support::route_identity(&root, "runner");
                let data = Arc::get_mut(&mut identity.0).unwrap();
                data.role = RouteRole::ToolProviderV1;
                data.tool_result_body = tool_result_body;
                data.held_reply = tool_result_body;
                data.held_update = tool_result_body;
                data.scope = Some(serde_json::from_value(json!({
                    "owner": {"kind":"reserved", "module_id":principal.strip_prefix("reserved:").unwrap()},
                    "ref":scope.scope_ref, "scope_epoch":scope.scope_epoch,
                    "kind":"head", "owner_authorized":true,
                })).unwrap());
                let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                    &mut data.spawn_principal
                else {
                    unreachable!()
                };
                *principal_id = Some(principal.into());
                let routes = HashMap::from([(route_key(41, 1), identity)]);
                let (edge, _ready) = LedgerEdge::new();
                for body in [
                    json!({"name":"late_results", "arguments":{"since":null}}),
                    json!({"name":"tool.withdraw", "arguments":{"call_key":"late-edit"}}),
                ] {
                    let decoded = DecodedFrame {
                        parsed_body: Default::default(),
                        confinement: None,
                        launch_restore: None,
                        codemode_policies: None,
                        frame: Frame::build(
                            FrameType::Request,
                            control_flags(),
                            41,
                            1,
                            7,
                            serde_json::to_vec(&body).unwrap(),
                        )
                        .unwrap(),
                        phase_trace: PhaseTrace::new(Instant::now()),
                    };
                    let (writer, mut replies) = mpsc::channel(8);
                    edge.defer(
                        decoded,
                        &routes,
                        &executor,
                        &writer,
                        &Arc::new(DispatchPathMetrics::new()),
                    )
                    .ok()
                    .expect("v1 route serves custody operations");
                    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        reply.header.ty,
                        FrameType::Response,
                        "{}",
                        String::from_utf8_lossy(&reply.body)
                    );
                    let reply: Value = serde_json::from_slice(&reply.body).unwrap();
                    let delivered = if body["name"] == "late_results" {
                        let entries = reply["entries"].as_array().unwrap();
                        assert_eq!(entries.len(), if tool_result_body { 2 } else { 1 });
                        if tool_result_body {
                            assert_eq!(entries[0]["kind"], "held");
                            assert_eq!(entries[0]["held"], json!({"reason":"running"}));
                            assert!(
                                entries[0].get("result").is_none()
                                    && entries[0].get("structuredContent").is_none()
                            );
                        }
                        &entries.last().unwrap()["result"]
                    } else {
                        assert_eq!(reply["answer"], "completed");
                        &reply["result"]
                    };
                    assert_eq!(
                        delivered,
                        &json!({"content":[{"type":"text","text":"Edited fixture.rs"}], "isError":false})
                    );
                }
                let row = ledger::get_for_replay(&db.lock().unwrap(), &key)
                    .unwrap()
                    .unwrap();
                assert_eq!(row.tool_result_source.as_deref(), Some(source.as_slice()));
                assert_eq!(row.frame.unwrap().body, full);
                let entry: Value =
                    serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
                assert_eq!(
                    entry["result"]["structuredContent"]["metadata"]["diff"],
                    result.response.data["metadata"]["diff"]
                );
                ctx.clear_db();
                executor.remove_actor(&root);
            }
        }
    }

    /// Legacy routes keep refusing the custody ops by name: the ledger edge
    /// leaves them to the tool-call handler, which answers
    /// `unsupported_operation` without dispatching anything.
    #[tokio::test]
    async fn legacy_routes_refuse_custody_ops_by_name() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        for body in [
            json!({"name":"tool.withdraw", "arguments":{"call_key":"key"}}),
            json!({"name":"late_results", "arguments":{"since":null}}),
            json!({"name":"late_results.ack", "arguments":{"through":{"provider_incarnation":"x","seq":0}}}),
        ] {
            for scope in [None, Some(stamp("head"))] {
                assert!(
                    custody_exchange(body.clone(), RouteRole::Legacy, scope.clone())
                        .await
                        .is_none(),
                    "{body}"
                );
                let reply =
                    exchange_with_scope(body.clone(), RouteRole::Legacy, "session", vec![], scope)
                        .await;
                assert_eq!(error_body(&reply).code, "unsupported_operation", "{body}");
            }
        }
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
    }

    fn stamp(kind: &str) -> subc_protocol::scope::ScopeStamp {
        serde_json::from_value(json!({"owner": {"kind": "direct"}, "ref": "scope", "scope_epoch": 1, "kind": kind, "owner_authorized": true})).unwrap()
    }

    /// A scoped worker route on its own project and aft.db, with `pin.rs` in
    /// the project. The temporary directories must outlive the route.
    fn worker_route(
        role: RouteRole,
        call_mode: subc_protocol::call_mode::CallMode,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<AppContext>,
        RouteIdentity,
    ) {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("pin.rs"), "pub fn pinned_symbol() {}\n").unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().into()),
                file_access: Default::default(),
                ..Default::default()
            },
        ));
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.path().join("aft.db")).unwrap(),
        )));
        let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: ProjectRootId::from_path(&root).unwrap(),
            project_root: root.clone(),
            harness: "runner".into(),
            session: "designer".into(),
            role,
            trust: BindTrust::FirstParty,
            spawn_principal: AuthenticatedPrincipal::RouteBind {
                trust: PrincipalTrust::FirstParty,
                route_channel: 41,
                route_epoch: 1,
                project_root: root.clone(),
                harness: "runner".into(),
                session_id: "designer".into(),
                principal_id: Some("reserved:broca".into()),
            },
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::new(vec![]),
            scope: Some(stamp("worker")),
            run_scope: std::sync::OnceLock::new(),
            call_mode,
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }));
        (project, storage, ctx, identity)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_edit_carries_worker_and_untrusted_tool_policy_without_jailing_shared_services()
    {
        use crate::config::SandboxMode;
        let _guard = EXCHANGE_LOCK.lock().await;
        fn command_mode(policy: &crate::sandbox_spawn::ToolLaunchPolicy) -> String {
            let command = policy
                .command(std::ffi::OsStr::new("formatter-probe"), &[])
                .unwrap();
            if command.get_args().next() == Some(std::ffi::OsStr::new("sandbox-launch")) {
                let profile: crate::sandbox_profile::SandboxProfile =
                    serde_json::from_str(command.get_args().nth(2).unwrap().to_str().unwrap())
                        .unwrap();
                profile.mode.to_string()
            } else {
                "off".into()
            }
        }
        fn observe(request: RawRequest, ctx: &AppContext) -> Response {
            let policy = crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);
            let mode = command_mode(&policy);
            // LSP startup and other shared services see the original scopes,
            // not the formatter's per-call principal or worker jail.
            assert!(!crate::sandbox_spawn::worker_jail_active());
            assert_eq!(
                crate::sandbox_spawn::current_authenticated_principal(),
                AuthenticatedPrincipal::FirstParty
            );
            Response::success(request.id, json!({"tool_mode": mode}))
        }
        for (worker_mode, untrusted) in [
            (SandboxMode::Off, false),
            (SandboxMode::Standard, false),
            (SandboxMode::Strict, false),
            (SandboxMode::Standard, true),
        ] {
            let (_project, storage, ctx, mut identity) = worker_route(
                RouteRole::ToolProviderV1,
                subc_protocol::call_mode::CallMode::Classic,
            );
            let operator_binary = storage.path().join("operator-aft");
            std::fs::write(&operator_binary, "operator executable fixture").unwrap();
            let _launcher = aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
                &identity.project_root,
                operator_binary.clone(),
            );
            ctx.update_config(|config| {
                config.gh_shim.binary_path = Some(operator_binary);
                config.sandbox.profile.head = if worker_mode == SandboxMode::Off {
                    SandboxMode::Strict
                } else {
                    SandboxMode::Off
                };
                config.sandbox.profile.worker = worker_mode;
            });
            let data = Arc::get_mut(&mut identity.0).unwrap();
            let mut scope = stamp("worker");
            scope.owner = Principal::Reserved {
                module_id: "prefrontal".into(),
            };
            data.scope = Some(scope);
            if untrusted {
                data.trust = BindTrust::Untrusted;
                if let AuthenticatedPrincipal::RouteBind { trust, .. } = &mut data.spawn_principal {
                    *trust = PrincipalTrust::Untrusted;
                }
            }
            assert!(super::super::access_grants::alfonso_worker(&identity));
            let expected = if untrusted {
                SandboxMode::Strict
            } else {
                worker_mode
            };
            let run = PlainToolRun {
                read_rules: None,
                progress: None,
                speech_seed: None,
                bare_name: "write".into(),
                arguments: json!({"path": "pin.rs", "content": "pub fn edited() {}\n"}),
                format_context: Default::default(),
                tool_call_context: ToolCallContext {
                    project_root: identity.project_root.clone(),
                    session_id: Some(identity.session.clone()),
                    request_id: "tool-policy-dispatch".into(),
                    diagnostics_on_edit: false,
                    preview: false,
                    edit_slot_survives: None,
                    report_registration_downgrade: false,
                    standard_edit_grammar: true,
                    head_catalog_key: None,
                    disabled_tools: None,
                    worker_session: true,
                    host_tool_names: None,
                },
                dispatch: observe,
                bind_trust: identity.trust,
                identity,
                request_id: "tool-policy-dispatch".into(),
                ledger_key: None,
                io_budget: crate::bounded_io::Budget::after(Duration::from_secs(30)),
                approved_io_window: None,
                reply_deadline: Instant::now() + Duration::from_secs(30),
            };
            let (done, completion) = oneshot::channel();
            let job = run.job(
                crate::access_policy::AskRoute::Lowered,
                PhaseTrace::new(Instant::now()),
                done,
            );
            let reads = usize::from(
                expected == SandboxMode::Strict
                    || (expected == SandboxMode::Standard && !cfg!(target_os = "linux")),
            );
            crate::worker_jail_canary::with_test_preparation_home(storage.path(), reads, || {
                let response = job(&ctx);
                assert_eq!(
                    response.data["tool_mode"],
                    expected.to_string(),
                    "{}",
                    response.data
                );
            });
            completion.await.unwrap();
            // A later standalone/head request must not inherit the worker policy.
            let head = crate::sandbox_spawn::ToolLaunchPolicy::for_request(&ctx);
            assert_eq!(
                command_mode(&head),
                ctx.config().sandbox.profile.head.to_string()
            );
        }
    }

    /// Building a worker's formatter launch policy creates a private task
    /// directory and a full sandbox profile, which used to happen before
    /// dispatch on every mutating worker call. Calls that launch no formatter
    /// or checker must not build it at all; a call that launches tools builds
    /// it once and shares it across its commands; and a policy that cannot be
    /// built refuses with exactly the text it gave when it was built up front.
    #[cfg(unix)]
    #[tokio::test]
    async fn worker_edit_builds_tool_launch_policy_only_when_a_tool_launches() {
        use crate::sandbox_spawn::{SandboxTaskKind, ToolLaunchPolicy};
        let _guard = EXCHANGE_LOCK.lock().await;
        /// Content `launch` makes the call build a formatter command and,
        /// through a second policy handle, a checker command (building a
        /// command is what resolves the policy); any other content builds no
        /// tool command.
        fn observe(request: RawRequest, ctx: &AppContext) -> Response {
            let policy = ToolLaunchPolicy::for_request(ctx);
            if request.params["content"].as_str() != Some("launch") {
                return Response::success(request.id, json!({"launched": false}));
            }
            let formatter = policy
                .command(std::ffi::OsStr::new("formatter-probe"), &[])
                .map(|_| ());
            let nested = ToolLaunchPolicy::for_request(ctx);
            let checker = nested
                .command(std::ffi::OsStr::new("checker-probe"), &[])
                .map(|_| ());
            match (formatter, checker) {
                (Ok(()), Ok(())) => Response::success(request.id, json!({"launched": true})),
                (Err(formatter), Err(checker)) => {
                    assert_eq!(formatter, checker);
                    Response::success(request.id, json!({"refusal": formatter}))
                }
                other => panic!("one call's tools must share one policy: {other:?}"),
            }
        }
        let (_project, storage, ctx, mut identity) = worker_route(
            RouteRole::ToolProviderV1,
            subc_protocol::call_mode::CallMode::Classic,
        );
        let operator_binary = storage.path().join("operator-aft");
        std::fs::write(&operator_binary, "operator executable fixture").unwrap();
        let _launcher =
            aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
                &identity.project_root,
                operator_binary.clone(),
            );
        ctx.update_config(|config| {
            config.gh_shim.binary_path = Some(operator_binary);
            config.sandbox.profile.worker = crate::config::SandboxMode::Standard;
        });
        let data = Arc::get_mut(&mut identity.0).unwrap();
        let mut scope = stamp("worker");
        scope.owner = Principal::Reserved {
            module_id: "prefrontal".into(),
        };
        data.scope = Some(scope);
        assert!(super::super::access_grants::alfonso_worker(&identity));
        let root = identity.project_root.clone();
        crate::sandbox_spawn::install_sandbox_spawn_test_seam(root.clone());
        let tool_policy_builds = || {
            crate::sandbox_spawn::sandbox_spawn_test_observations(&root)
                .into_iter()
                .filter(|observation| observation.task_kind == SandboxTaskKind::ExternalTool)
                .count()
        };
        let call = |content: &str, profile_reads: usize| -> Value {
            let run = PlainToolRun {
                read_rules: None,
                progress: None,
                speech_seed: None,
                bare_name: "write".into(),
                arguments: json!({"path": "pin.rs", "content": content}),
                format_context: Default::default(),
                tool_call_context: ToolCallContext {
                    project_root: identity.project_root.clone(),
                    session_id: Some(identity.session.clone()),
                    request_id: "tool-policy-lazy".into(),
                    diagnostics_on_edit: false,
                    preview: false,
                    edit_slot_survives: None,
                    report_registration_downgrade: false,
                    standard_edit_grammar: true,
                    head_catalog_key: None,
                    disabled_tools: None,
                    worker_session: true,
                    host_tool_names: None,
                },
                dispatch: observe,
                bind_trust: identity.trust,
                identity: identity.clone(),
                request_id: "tool-policy-lazy".into(),
                ledger_key: None,
                io_budget: crate::bounded_io::Budget::after(Duration::from_secs(30)),
                approved_io_window: None,
                reply_deadline: Instant::now() + Duration::from_secs(30),
            };
            let (done, _completion) = oneshot::channel();
            let job = run.job(
                crate::access_policy::AskRoute::Lowered,
                PhaseTrace::new(Instant::now()),
                done,
            );
            // A call that launches nothing must not prepare the account-home
            // marker on Seatbelt. Linux Standard leaves it to the launcher.
            crate::worker_jail_canary::with_test_preparation_home(
                storage.path(),
                profile_reads,
                || job(&ctx).data,
            )
        };
        let standard_profile_reads = usize::from(!cfg!(target_os = "linux"));

        for _ in 0..5 {
            let data = call("pub fn edited() {}\n", 0);
            assert_eq!(data["launched"], false, "{data}");
        }
        assert_eq!(
            tool_policy_builds(),
            0,
            "worker calls that launch no tool must not build a launch policy"
        );

        let data = call("launch", standard_profile_reads);
        assert_eq!(data["launched"], true, "{data}");
        assert_eq!(
            tool_policy_builds(),
            1,
            "one call's formatter and checker must share one launch policy"
        );

        // A file where the task directories belong makes the policy's private
        // tool directory impossible to create, so the policy refuses.
        let task_root = storage.path().join("bash-tasks");
        if task_root.is_dir() {
            std::fs::remove_dir_all(&task_root).unwrap();
        }
        std::fs::write(&task_root, "not a directory").unwrap();
        let data = call("launch", 0);
        let built_up_front = crate::sandbox_spawn::with_authenticated_principal(
            identity.spawn_principal.clone(),
            || {
                crate::sandbox_spawn::with_worker_jail(true, || {
                    crate::log_ctx::with_issuer(identity.session.clone(), &identity.harness, || {
                        ToolLaunchPolicy::resolve(&ctx)
                    })
                })
            },
        );
        let expected = built_up_front
            .command(std::ffi::OsStr::new("formatter-probe"), &[])
            .map(|_| ())
            .unwrap_err();
        assert!(
            expected
                .starts_with("sandbox_unavailable: failed to allocate a private tool directory"),
            "{expected}"
        );
        assert_eq!(data["refusal"], expected, "{data}");
        crate::sandbox_spawn::clear_sandbox_spawn_test_seam(&root);
    }

    /// Fetch the worker catalog with `confine: "root"`, which saves the fence.
    async fn confine_route(
        identity: &RouteIdentity,
        ctx: &Arc<AppContext>,
        metrics: &Arc<DispatchPathMetrics>,
    ) {
        let reply = exchange_with_actor(
            json!({"op":"tool.catalog","preset":"worker","params":{"confine":"root"}}),
            identity.clone(),
            ctx.clone(),
            metrics,
            |_, _| panic!("catalog reached file dispatch"),
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let catalog: Value = serde_json::from_slice(&reply.body).unwrap();
        let names = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, ["read", "grep", "glob", "outline"]);
    }

    #[tokio::test]
    async fn confined_route_dispatch_uses_saved_policy_and_public_outline_name() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let (_project, _storage, ctx, identity) = worker_route(
            RouteRole::ToolProviderV1,
            subc_protocol::call_mode::CallMode::Classic,
        );
        let metrics = Arc::new(DispatchPathMetrics::new());
        confine_route(&identity, &ctx, &metrics).await;
        let reply = exchange_with_actor(json!({"op":"tool.call", "preset":"worker", "name":"outline", "arguments":{"target":"pin.rs"}}), identity.clone(), ctx.clone(), &metrics, |request, ctx| {
            assert_eq!(request.command, "outline");
            assert!(ctx.request_force_restrict(&request.id));
            crate::commands::outline::handle_outline(&request, ctx)
        }).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let result: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(result["isError"], false, "{result}");
        assert!(result.get("structuredContent").is_none(), "{result}");
        assert!(String::from_utf8_lossy(&reply.body).contains("pinned_symbol"));
        for name in ["bash", "inspect", "write"] {
            let reply = exchange_with_actor(
                json!({"op":"tool.call", "preset":"head", "name":name,"arguments":{}}),
                identity.clone(),
                ctx.clone(),
                &metrics,
                |_, _| panic!("unoffered tool reached dispatch"),
            )
            .await;
            assert_eq!(error_body(&reply).code, "tool_not_offered_confined");
        }
    }

    /// A search that waits for the first text index leaves the plain tool-call
    /// path. It is still refused outside the confined root.
    #[tokio::test]
    async fn confined_search_deferred_for_the_first_index_is_fenced() {
        use aft_engine::test_bridge::display_data;
        let _guard = EXCHANGE_LOCK.lock().await;
        let (project, _storage, ctx, identity) = worker_route(
            RouteRole::ToolProviderV1,
            subc_protocol::call_mode::CallMode::Classic,
        );
        ctx.update_config(|config| {
            config.indexes.trigram = true;
            config.indexes.semantic = false;
        });
        let root = project.path().canonicalize().unwrap();
        let _hold = display_data::data_layer::runtime::hold_builds_for_test(&root);
        display_data::surfaces::bind_for_test(&ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        confine_route(&identity, &ctx, &metrics).await;
        assert!(crate::commands::semantic_search::first_text_index_wait_needed(&ctx));
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("out.rs"), "fn pinned_symbol() {}\n").unwrap();
        let reply = exchange_with_actor(
            json!({"op":"tool.call", "preset":"worker", "name":"search", "arguments":{"query":"pinned_symbol", "path":outside.path()}}),
            identity.clone(),
            ctx.clone(),
            &metrics,
            |_, _| panic!("the search was not deferred"),
        )
        .await;
        let text = String::from_utf8_lossy(&reply.body);
        assert!(
            text.contains("is not available in this confined root"),
            "{text}"
        );
        assert!(!text.contains("out.rs"), "{text}");
    }

    /// Every route kind and call mode still accepts the old `aft_` spellings
    /// after confinement. An unconfined worker is still refused them.
    #[tokio::test]
    async fn confined_legacy_aliases_run_on_every_route_and_call_mode() {
        use subc_protocol::call_mode::CallMode;
        let _guard = EXCHANGE_LOCK.lock().await;
        let modes = [CallMode::Classic, CallMode::Codemode, CallMode::Flow];
        for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
            for (mode, (alias, arguments)) in modes.iter().flat_map(|mode| {
                [
                    ("aft_outline", json!({"target":"pin.rs"})),
                    (
                        "aft_zoom",
                        json!({"batch":[{"target":"pin.rs", "symbols":"pinned_symbol"}]}),
                    ),
                    ("aft_search", json!({"pattern":"pinned_symbol"})),
                ]
                .map(|call| (mode, call))
            }) {
                let label = format!("{role:?} {mode:?} {alias}");
                let (_project, _storage, ctx, identity) = worker_route(role, mode.clone());
                let metrics = Arc::new(DispatchPathMetrics::new());
                let mut body = json!({"preset":"worker", "name":alias, "arguments":arguments});
                if role == RouteRole::ToolProviderV1 {
                    body["op"] = json!("tool.call");
                }
                ACTIONS.store(0, Ordering::SeqCst);
                let reply = exchange_with_actor(
                    body.clone(),
                    identity.clone(),
                    ctx.clone(),
                    &metrics,
                    |request, _| {
                        ACTIONS.fetch_add(1, Ordering::SeqCst);
                        Response::success(request.id, json!({}))
                    },
                )
                .await;
                let text = String::from_utf8_lossy(&reply.body);
                assert_eq!(
                    ACTIONS.load(Ordering::SeqCst),
                    0,
                    "{label} unconfined: {text}"
                );
                assert!(
                    text.contains("unknown_tool") || text.contains("call_mode_unsupported"),
                    "{label} unconfined: {text}"
                );

                confine_route(&identity, &ctx, &metrics).await;
                let reply = exchange_with_actor(
                    body,
                    identity.clone(),
                    ctx.clone(),
                    &metrics,
                    |request, ctx| {
                        assert!(ctx.request_force_restrict(&request.id));
                        match request.command.as_str() {
                            "outline" => crate::commands::outline::handle_outline(&request, ctx),
                            "zoom" => crate::commands::zoom::handle_zoom(&request, ctx),
                            "semantic_search" => {
                                crate::commands::semantic_search::handle_semantic_search(
                                    &request, ctx,
                                )
                            }
                            other => panic!("{other} is not a confined command"),
                        }
                    },
                )
                .await;
                let text = String::from_utf8_lossy(&reply.body);
                assert_eq!(reply.header.ty, FrameType::Response, "{label}: {text}");
                assert!(text.contains("pinned_symbol"), "{label}: {text}");
            }
        }
    }

    fn error_body(reply: &WriterFrame) -> subc_protocol::ErrorBody {
        assert_eq!(reply.header.ty, FrameType::Error);
        serde_json::from_slice(&reply.body).unwrap()
    }

    fn presets_health(metrics: &DispatchPathMetrics) -> Value {
        metrics.snapshot(&HashMap::new())["tool_call_presets"].clone()
    }

    /// Every route kind, with and without a preset, through the real tool-call
    /// handler on legacy and v1 routes alike. A missing preset gets `head` on
    /// an unscoped route and the scope's own kind on a `head` or `worker`
    /// scope, which is how the MCP gateway's sessions run. On any other scope
    /// kind it is refused by name before dispatch.
    #[tokio::test]
    async fn missing_preset_takes_the_route_scope_kind() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
            for preset in [None, Some("head"), Some("worker")] {
                for scope in [
                    None,
                    Some(stamp("worker")),
                    Some(stamp("head")),
                    Some(stamp("ephemeral")),
                ] {
                    ACTIONS.store(0, Ordering::SeqCst);
                    let scoped = scope.is_some();
                    let declares_no_role = scope.as_ref().is_some_and(|stamp| {
                        !matches!(stamp.kind, ScopeKind::Head | ScopeKind::Worker)
                    });
                    let mut body = json!({"name": "grep", "arguments": {"pattern":"x"}});
                    if let Some(preset) = preset {
                        body["preset"] = json!(preset);
                    }
                    let metrics = Arc::new(DispatchPathMetrics::new());
                    let label = format!(
                        "{role:?} preset={preset:?} scope={:?}",
                        scope.as_ref().map(|stamp| stamp.kind)
                    );
                    let reply =
                        exchange_with_metrics(body, role, "session", vec![], scope, &metrics).await;
                    if declares_no_role && preset.is_none() {
                        let error = error_body(&reply);
                        assert_eq!(error.code, "invalid_request", "{label}");
                        assert_eq!(error.detail.unwrap()["field"], "preset", "{label}");
                        assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{label} dispatched");
                    } else {
                        assert_eq!(reply.header.ty, FrameType::Response, "{label}");
                        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1, "{label}");
                    }
                    let health = presets_health(&metrics);
                    let presetless = u64::from(!scoped && preset.is_none());
                    assert_eq!(
                        health["tool_calls_without_preset"]["total"], presetless,
                        "{label}: {health}"
                    );
                    if presetless == 1 {
                        assert_eq!(
                            health["tool_calls_without_preset"]["by_harness"]["runner"],
                            1
                        );
                    }
                    assert_eq!(
                        health["scoped_routes_with_tool_calls"],
                        u64::from(scoped),
                        "{label}: {health}"
                    );
                }
            }
        }
    }

    /// The AFT plugins name `head` or `worker` on every call (the bridge's
    /// `callPresetFor`), so a plugin route that the daemon stamped with a
    /// scope keeps serving them, and the named preset outranks the scope's
    /// kind.
    #[tokio::test]
    async fn scoped_plugin_style_calls_naming_a_preset_are_served() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for (body, worker) in [
            (
                json!({"name": "status", "arguments": {}, "preset": "head"}),
                false,
            ),
            (
                json!({"name": "status", "arguments": {}, "preset": "worker", "worker_session": true}),
                true,
            ),
        ] {
            ACTIONS.store(0, Ordering::SeqCst);
            WORKER_ACTIONS.store(0, Ordering::SeqCst);
            let reply = exchange_with_scope(
                body.clone(),
                RouteRole::Legacy,
                "session",
                vec![],
                Some(stamp("head")),
            )
            .await;
            assert_eq!(reply.header.ty, FrameType::Response, "{body}");
            assert_eq!(ACTIONS.load(Ordering::SeqCst), 1, "{body}");
            assert_eq!(
                WORKER_ACTIONS.load(Ordering::SeqCst),
                usize::from(worker),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn call_presets_refuse_unknown_names_and_reader_tools_on_every_route() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
            for scope in [None, Some(stamp("worker"))] {
                ACTIONS.store(0, Ordering::SeqCst);
                let label = format!("{role:?} scoped={}", scope.is_some());
                let unknown = error_body(
                    &exchange_with_scope(
                        json!({"name": "write", "arguments": {}, "preset": "main"}),
                        role,
                        "session",
                        vec![],
                        scope.clone(),
                    )
                    .await,
                );
                assert_eq!(unknown.code, "invalid_request", "{label}");
                assert_eq!(unknown.detail.unwrap()["field"], "preset", "{label}");
                assert!(
                    unknown.message.contains("\"main\""),
                    "{label}: {}",
                    unknown.message
                );
                let refused = error_body(
                    &exchange_with_scope(
                        json!({"name": "write", "arguments": {}, "preset": "reader"}),
                        role,
                        "session",
                        vec![],
                        scope.clone(),
                    )
                    .await,
                );
                assert_eq!(refused.code, "unknown_tool", "{label}");
                let detail = refused.detail.unwrap();
                assert_eq!(detail["tool"], "write", "{label}");
                assert_eq!(detail["preset"], "reader", "{label}");
                assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{label} dispatched");
                let reply = exchange_with_scope(
                    json!({"name": "glob", "arguments": {"pattern": "*.none"}, "preset": "reader"}),
                    role,
                    "session",
                    vec![],
                    scope,
                )
                .await;
                assert_eq!(reply.header.ty, FrameType::Response, "{label}");
            }
        }
    }

    /// A legacy call with no preset reaches dispatch exactly as before presets
    /// existed: the same request, with the plugins' worker flag still the only
    /// thing that makes it a worker.
    #[tokio::test]
    async fn presetless_legacy_calls_dispatch_byte_identically() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for flag in [false, true] {
            ACTIONS.store(0, Ordering::SeqCst);
            WORKER_ACTIONS.store(0, Ordering::SeqCst);
            LAST_DISPATCH.lock().unwrap().take();
            let mut body = json!({"name": "status", "arguments": {}});
            if flag {
                body["worker_session"] = json!(true);
            }
            let reply = exchange_with_scope(body, RouteRole::Legacy, "session", vec![], None).await;
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(WORKER_ACTIONS.load(Ordering::SeqCst), usize::from(flag));
            let dispatched = LAST_DISPATCH.lock().unwrap().take().unwrap();
            let mut expected = json!({"command": "status", "session_id": "session", "params": {}});
            if flag {
                expected["params"]["worker_session"] = json!(true);
            }
            assert_eq!(dispatched, expected, "flag={flag}");
        }
    }

    #[tokio::test]
    async fn legacy_status_only_forwards_passive_opt_in_and_keeps_the_bound_session() {
        let _guard = EXCHANGE_LOCK.lock().await;
        for (passive, expected) in [
            (json!(true), json!({"passive": true})),
            (json!(false), json!({})),
            (json!("true"), json!({})),
        ] {
            LAST_DISPATCH.lock().unwrap().take();
            let body = json!({
                "name": "status", "preset": "head",
                "arguments": {
                    "passive": passive,
                    "session_id": "other",
                    "removal_storage_dir": "ignored",
                }
            });
            let reply = exchange_with_scope(body, RouteRole::Legacy, "bound", vec![], None).await;
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(
                LAST_DISPATCH.lock().unwrap().take(),
                Some(json!({"command": "status", "session_id": "bound", "params": expected}))
            );
        }
    }

    #[tokio::test]
    async fn legacy_provider_calls_are_unsupported_without_actions() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let mut failures = Vec::new();
        for op in ["tool.call", "tool.withdraw"] {
            let reply = exchange(
                json!({"op":op, "name":"status", "arguments":{}}),
                RouteRole::Legacy,
                "session",
                vec![],
            )
            .await;
            let actions = ACTIONS.load(Ordering::SeqCst);
            if reply.header.ty != FrameType::Error {
                failures.push(format!(
                    "{op}: expected Error unsupported_operation, got {:?}; actions={actions}",
                    reply.header.ty
                ));
            } else {
                let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
                if error.code != "unsupported_operation" || actions != 0 {
                    failures.push(format!("{op}: code={}, actions={actions}", error.code));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    #[tokio::test]
    async fn legacy_route_keeps_ordinary_management_and_opaque_pin_behavior() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        for body in [
            json!({"name":"status", "arguments":{}}),
            json!({"name":"status", "arguments":{}, "call_key":"legacy-key", "schema_pin":"opaque-pin"}),
        ] {
            let reply = exchange(body, RouteRole::Legacy, "session", vec![]).await;
            assert_eq!(reply.header.ty, FrameType::Response);
            let response: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(response["isError"], false);
            assert_eq!(response["structuredContent"]["success"], true);
        }
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 2);
        let reply = exchange(
            json!({"op": crate::commands::health_digest::HEALTH_DIGEST_OPERATION, "params":{}}),
            RouteRole::Legacy,
            "session",
            vec![],
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
    }

    #[test]
    fn legacy_value_decoding_collapses_duplicate_fields_unlike_base_bytes() {
        let bytes = br#"{"name":"write","name":"status","arguments":{}}"#;
        assert!(serde_json::from_slice::<RouteRequest>(bytes).is_err());
        let envelope: Value = serde_json::from_slice(bytes).unwrap();
        let RouteRequest::ToolCall(call) = decode_legacy_route_request(envelope).unwrap() else {
            panic!("expected tool call")
        };
        assert_eq!(call.name, "status");
    }

    #[tokio::test]
    async fn unknown_operations_on_tool_provider_route_return_protocol_errors() {
        let _guard = EXCHANGE_LOCK.lock().await;
        let unknown = exchange(
            json!({"op":"example.not_served","params":{}}),
            RouteRole::Legacy,
            "session",
            vec![],
        )
        .await;
        assert_eq!(unknown.header.ty, FrameType::Error);
        let error = error_body(&unknown);
        assert_eq!(error.code, "unknown_op");
        assert_eq!(
            error.message,
            "aft does not serve op \"example.not_served\" on this route"
        );

        let known = exchange(
            json!({"op":"tool.catalog","params":{}}),
            RouteRole::Legacy,
            "session",
            vec![],
        )
        .await;
        assert_eq!(known.header.ty, FrameType::Response);
    }

    async fn assert_v1_zoom_alias_dispatch_matches_batch(target: &str, arguments: Value) {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let canonical = exchange(
            json!({"name":"zoom", "arguments":{
                "batch":[{"target":target,"symbols":"parse"}],
                "contextLines":2,"callgraph":true
            }}),
            RouteRole::ToolProviderV1,
            "session",
            vec![],
        )
        .await;
        assert_eq!(canonical.header.ty, FrameType::Response);
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
        let expected = LAST_DISPATCH.lock().unwrap().clone().unwrap();
        assert_eq!(expected["command"], "zoom");

        let reply = exchange(
            json!({"name":"zoom", "arguments":arguments}),
            RouteRole::ToolProviderV1,
            "session",
            vec![],
        )
        .await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "legacy zoom arguments {arguments} were refused: {}",
            String::from_utf8_lossy(&reply.body)
        );
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 2);
        assert_eq!(*LAST_DISPATCH.lock().unwrap(), Some(expected));
    }

    #[tokio::test]
    async fn v1_zoom_path_alias_dispatch_matches_batch() {
        let target = std::env::current_dir().unwrap().join("zoom-alias.ts");
        let target = target.to_str().unwrap();
        assert_v1_zoom_alias_dispatch_matches_batch(
            target,
            json!({"path":target,"symbols":"parse","contextLines":2,"callgraph":true}),
        )
        .await;
    }

    #[tokio::test]
    async fn v1_zoom_targets_alias_dispatch_matches_batch() {
        let target = std::env::current_dir().unwrap().join("zoom-alias.ts");
        let target = target.to_str().unwrap();
        assert_v1_zoom_alias_dispatch_matches_batch(
            target,
            json!({"targets":[{"path":target,"symbols":"parse"}],"contextLines":2,"callgraph":true}),
        )
        .await;
    }

    #[tokio::test]
    async fn v1_zoom_mixed_batch_and_path_keeps_refusal() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        let reply = exchange(
            json!({"name":"zoom", "arguments":{
                "batch":[{"target":"module.ts","symbols":"parse"}],
                "path":"other.ts","symbols":"parse"
            }}),
            RouteRole::ToolProviderV1,
            "session",
            vec![],
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let error = error_body(&reply);
        assert_eq!(error.code, errors::INVALID_REQUEST);
        assert_eq!(error.detail, Some(json!({"field":"path"})));
        assert!(error
            .message
            .starts_with("Argument \"path\" is not in the served schema."));
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn v1_reading_call_runs_without_its_unknown_arguments_and_names_them() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        for (name, arguments, line) in [
            (
                "zoom",
                json!({"bogus":true,"path":"module.ts","symbols":"parse"}),
                "Ignored: `bogus` isn't an argument of zoom.",
            ),
            // `case_sensitive` is for AFT's own hosts, so a runner's call must
            // not reach the command with it.
            (
                "grep",
                json!({"pattern":"x","case_sensitive":false}),
                "Ignored: `case_sensitive` isn't an argument of grep.",
            ),
        ] {
            let reply = exchange(
                json!({"name":name, "arguments":arguments}),
                RouteRole::ToolProviderV1,
                "session",
                vec![],
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{body}");
            let text = body["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with(line), "{text}");
        }
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 2);
        let last = LAST_DISPATCH.lock().unwrap().take().unwrap();
        assert_eq!(last["params"]["case_sensitive"], true, "{last}");
    }

    #[tokio::test]
    async fn recognized_operations_and_v1_refusals_never_dispatch_legacy_actions() {
        let _guard = EXCHANGE_LOCK.lock().await;
        ACTIONS.store(0, Ordering::SeqCst);
        for op in [
            "role.describe",
            "tool.catalog",
            "tool.call",
            "tool.withdraw",
            "late_results",
            "late_results.ack",
        ] {
            for malformed in [false, true] {
                let body = json!({"op": op, "params": if malformed {json!(false)} else {json!({})}, "name": "write", "arguments": {"filePath": "action", "content": "mutate"}});
                let reply = exchange(body, RouteRole::Legacy, "session", vec![]).await;
                assert_eq!(
                    ACTIONS.load(Ordering::SeqCst),
                    0,
                    "{op} fell through to legacy"
                );
                if !matches!(op, "role.describe" | "tool.catalog") {
                    assert_eq!(reply.header.ty, FrameType::Error);
                }
            }
        }
        for name in ["bash_status", "bash_kill", "bash_write"] {
            for args in [
                json!({"task_id": "x"}),
                json!({"taskId": "x"}),
                json!({"task_id":"x","taskId":"x"}),
            ] {
                let reply = exchange(
                    json!({"name":name,"arguments":args}),
                    RouteRole::ToolProviderV1,
                    "session",
                    vec![name.into()],
                )
                .await;
                let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(error.code, "tool_disabled");
                assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
            }
        }
        let request = json!({"name":"write", "arguments":{"filePath":"action","content":"mutate","foreground_orchestrate":true}});
        let reply = exchange(request.clone(), RouteRole::ToolProviderV1, "", vec![]).await;
        assert_eq!(
            serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body)
                .unwrap()
                .detail
                .unwrap()["field"],
            "session"
        );
        let reply = exchange(
            request.clone(),
            RouteRole::ToolProviderV1,
            "session",
            vec![],
        )
        .await;
        assert_eq!(
            serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body)
                .unwrap()
                .detail
                .unwrap()["field"],
            "foreground_orchestrate"
        );
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
        // A pure legacy tool is deliberately allowed to carry extra arguments and
        // a missing session, without requiring a working database.
        let reply = exchange(
            json!({"name":"status","arguments":{"foreground_orchestrate":true}}),
            RouteRole::Legacy,
            "",
            vec![],
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
    }

    #[cfg(test)]
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    #[cfg(test)]
    use aft_engine::test_bridge::bash_remote::BgTaskTestExt as _;
    #[cfg(test)]
    #[cfg(not(windows))]
    use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;
    #[cfg(test)]
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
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
        let db = std::sync::Arc::new(crate::db::DbMutex::new(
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
        assert!(aft_base::process_identity::is_process_alive(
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
        let db = std::sync::Arc::new(crate::db::DbMutex::new(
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
        ctx.set_db(std::sync::Arc::new(crate::db::DbMutex::new(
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
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(30), ready.recv())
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
        ctx.set_db(std::sync::Arc::new(crate::db::DbMutex::new(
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
        ctx.set_db(std::sync::Arc::new(crate::db::DbMutex::new(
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

    /// A runner may ask while a call still stands behind another one of its
    /// step. AFT answers `not_waiting`, but the message goes on waiting for
    /// this call, so the call has to end as soon as it waits.
    #[tokio::test]
    async fn a_yield_that_came_too_early_lets_the_call_go_once_it_waits() {
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("early-yield");
        let route = route_key(42, 1);
        for ends_instead in [false, true] {
            let mut identity = test_support::route_identity(&root, "session");
            let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            data.call_yield = true;
            data.scope = Some(
                subc_protocol::scope::ScopeStamp::new(
                    subc_protocol::Principal::Direct,
                    "scope",
                    1,
                    subc_protocol::scope::ScopeKind::Head,
                )
                .with_owner_authorized(true),
            );
            let key = LedgerEdge::key(&identity, "early");
            let (edge, _ready) =
                LedgerEdge::new_with_yield_admission_wait(Duration::from_millis(20));
            edge.calls.lock().unwrap().insert(
                (route, 7),
                LedgerCall {
                    root: root.clone(),
                    key: key.clone(),
                    shell: false,
                    detached: false,
                    detach_ready: None,
                    expires_at: Instant::now() + Duration::from_secs(60),
                    withdrawn: None,
                    yieldable: Some(crate::subc::call_yield::YieldableTool::BashWatch),
                    yielded: false,
                    custody_identity: None,
                },
            );
            let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
            let executor = std::sync::Arc::new(crate::context::Executor::new());
            let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
            let body = json!({"name":"tool.yield", "arguments":{"call_key":key.call_key, "reason":"person_message"}});
            edge.call_yield(
                yield_admission_request(8, body.clone()),
                &body,
                &identity,
                &executor,
                &writer,
                &metrics,
            );
            let reply = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&reply.body).unwrap(),
                json!({"answer":"not_yieldable", "reason":"not_waiting"})
            );
            let _signal;
            if ends_instead {
                edge.calls.lock().unwrap().clear();
            } else {
                assert_eq!(edge.kept_yields.lock().unwrap().len(), 1);
                _signal = metrics.watch_yields.register(route, 7, None);
            }
            tokio::time::timeout(Duration::from_secs(20), async {
                while !edge.kept_yields.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a kept yield ends with its call or its wait");
            let yielded = edge
                .calls
                .lock()
                .unwrap()
                .get(&(route, 7))
                .map(|call| call.yielded);
            assert_eq!(yielded, (!ends_instead).then_some(true));
        }
    }

    #[tokio::test]
    async fn person_message_yield_with_setting_off_is_not_kept_during_admission() {
        use crate::subc::*;

        let (_dir, root) = test_support::test_root("yield-off-during-admission");
        let mut identity =
            test_support::route_identity(&root, "session").with_detach_on_user_message(false);
        let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
        data.role = RouteRole::ToolProviderV1;
        data.call_yield = true;
        let mut stamp = subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "thalamus-harness".into(),
            },
            "scope",
            1,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true);
        stamp.attributes.personal = Some(true);
        data.scope = Some(stamp);

        let (edge, _) = LedgerEdge::new_with_yield_admission_wait(Duration::from_millis(20));
        let request = yield_admission_request(
            7,
            json!({
                "name":"bash_watch", "call_key":"queued-watch", "arguments":{"taskId":"pending-watch"}
            }),
        );
        edge.note_received(
            &request,
            &std::collections::HashMap::from([(route_key(42, 1), identity.clone())]),
        );
        let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
        let body = json!({"name":"tool.yield", "arguments":{"call_key":"queued-watch", "reason":"person_message"}});
        edge.call_yield(
            yield_admission_request(8, body.clone()),
            &body,
            &identity,
            &executor,
            &writer,
            &metrics,
        );
        let reply = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap(),
            json!({"answer":"not_yieldable", "reason":"setting_off"})
        );
        assert!(edge.kept_yields.lock().unwrap().is_empty());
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
            let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
            let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
            assert!(edge
                .drain_for_module_drain(&writer, &metrics)
                .unwrap()
                .is_empty());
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
    async fn drained_ledger_admission_never_dispatches_and_frees_its_key() {
        use crate::subc::*;
        let (_dir, root) = test_support::test_root("drained-ledger-admission");
        let ctx = test_support::test_ctx();
        ctx.set_db(std::sync::Arc::new(crate::db::DbMutex::new(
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
                    .recv_timeout(std::time::Duration::from_secs(30))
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
        let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
        assert!(edge
            .defer(decoded, &routes, &executor, &writer, &metrics)
            .is_ok());
        // The call is still being recorded. Telling its caller to retry now
        // would let the retry find the row this admission is about to write.
        assert!(edge
            .drain_for_module_drain(&writer, &metrics)
            .unwrap()
            .is_empty());
        assert!(receiver.try_recv().is_err());
        release_tx.send(()).unwrap();
        held.await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(15), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.header.corr, 7);
        let answer: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(answer["code"], "module_reloading");
        assert_eq!(answer["detail"]["retryable"], true);
        let key = LedgerEdge::key(routes.get(&route_key(42, 1)).unwrap(), "drain-key");
        {
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            assert!(crate::db::call_ledger::get(&conn, &key).unwrap().is_none());
        }
        assert!(ready.try_recv().is_err());
        assert!(receiver.try_recv().is_err());
        assert!(edge.calls.lock().unwrap().is_empty());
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
                attached_repeat: true,
                drained: false,
                stop_report: None,
                custody_identity: None,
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
        let (writer, _) = tokio::sync::mpsc::channel(1);
        let metrics = std::sync::Arc::new(crate::subc::DispatchPathMetrics::new());
        let frames = edge.drain_for_module_drain(&writer, &metrics).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].header.corr, 7);
        assert!(cancel.is_cancelled());
        assert!(terminal_claim.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!edge.has_waiting(&request()));
        assert!(edge
            .drain_for_module_drain(&writer, &metrics)
            .unwrap()
            .is_empty());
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
                drained: false,
                stop_report: None,
                custody_identity: None,
            },
        );
        let (frame, retained) = edge
            .finish_recorded_result(&request(), &key(), None)
            .unwrap();
        assert!(!retained);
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
                let db = Arc::new(crate::db::DbMutex::new(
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
                custody_identity: None,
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
            personal: None,
            custody_identity: None,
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

    fn held_shell(root: &ProjectRootId, key: crate::db::call_ledger::Key) -> LedgerCall {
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
            custody_identity: None,
        }
    }

    fn allow() -> DecodedFrame {
        DecodedFrame {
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
        }
    }

    #[tokio::test]
    async fn an_approval_is_recorded_while_a_long_read_runs() {
        use crate::db::call_ledger::{self as ledger, State};

        let (_dir, root) = test_support::test_root("authorization-beside-read");
        let ctx = test_support::test_ctx();
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&_dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let key = ledger::Key {
            carrier: "fixture".into(),
            call_key: "authorization".into(),
        };
        ledger::admit(&db.lock().unwrap(), &key, "digest", None, State::Prepared).unwrap();
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 4,
            read_cap: 2,
            ..Default::default()
        }));
        executor.register_actor(root.clone(), ctx);
        let (entered, reading) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let read = executor.submit_async(
            root.clone(),
            Lane::PureRead,
            "long-read".into(),
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(60));
                Response::success("long-read", json!({}))
            }),
        );
        reading.await.unwrap();

        let route = route_key(42, 3);
        let (edge, mut ready) = LedgerEdge::new();
        edge.calls
            .lock()
            .unwrap()
            .insert((route, 78), held_shell(&root, key.clone()));
        let asks = HashMap::from([(ReverseCorrKey { route, corr: 100 }, pending_ask(&root))]);
        assert!(edge.authorize(allow(), &asks, &executor).is_ok());
        let recorded = tokio::time::timeout(Duration::from_secs(10), ready.recv())
            .await
            .expect("the approval does not wait for the read")
            .unwrap();
        assert_eq!(recorded.frame.header.ty, FrameType::Response);
        let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
        assert_eq!(row.state, State::DispatchStarted);
        release.send(()).unwrap();
        read.await.unwrap();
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
            let db = Arc::new(crate::db::DbMutex::new(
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
        edge.calls
            .lock()
            .unwrap()
            .insert((route, 78), held_shell(&root, key));
        let reverse = ReverseCorrKey { route, corr: 100 };
        let mut asks = HashMap::from([(reverse, pending_ask(&root))]);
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

#[cfg(test)]
mod metadata_lane_tests {
    use super::super::*;

    #[tokio::test]
    async fn cold_catalog_does_not_wait_for_admission_validator_preparation() {
        const CHILD: &str = "AFT_TEST_COLD_CATALOG_VALIDATORS";
        const NAME: &str = "subc::tool_provider::metadata_lane_tests::cold_catalog_does_not_wait_for_admission_validator_preparation";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "cold catalog child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (entered, preparing) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        *super::VALIDATOR_BUILD_GATE.lock().unwrap() = Some((entered, held));
        let preparation = std::thread::spawn(super::prepare_admission);
        preparing
            .recv_timeout(Duration::from_secs(30))
            .expect("validator builder held before compiling");
        let (_dir, root) = test_support::test_root("cold-catalog-validators");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let mut replies_while_held = Vec::new();
        for (corr, preset) in [(7, "head"), (8, "worker"), (9, "reader")] {
            let (writer, mut replies) = mpsc::channel(8);
            let frame =
                Frame::build(FrameType::Request, control_flags(), 41, 1, corr, vec![]).unwrap();
            let requested_at = Instant::now();
            submit_provider_read(
                &writer,
                &frame,
                test_support::route_identity(&root, "cold-preflight"),
                &executor,
                &Arc::default(),
                &Arc::new(DispatchPathMetrics::new()),
                "tool.catalog",
                json!({"preset":preset}),
                PhaseTrace::new(requested_at),
                test_support::test_request_meta(),
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_millis(500), replies.recv()).await;
            replies_while_held.push((preset, requested_at.elapsed(), reply));
        }
        let compiled = super::VALIDATORS_COMPILED.load(Ordering::SeqCst);
        let preparation_started = Instant::now();
        release.send(()).unwrap();
        preparation
            .join()
            .expect("admission preparation completes after release");
        let preparation_elapsed = preparation_started.elapsed();
        for (preset, elapsed, reply) in replies_while_held {
            let reply = reply
                .expect("a cold catalog cannot depend on the held validator builder")
                .unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{preset}");
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert!(!body["tools"].as_array().unwrap().is_empty(), "{preset}");
            eprintln!(
                "cold catalog while validator preparation held: preset={preset} reply_ms={}",
                elapsed.as_millis()
            );
        }
        assert_eq!(
            compiled, 0,
            "metadata must not compile call-admission validators"
        );
        assert!(super::VALIDATORS_COMPILED.load(Ordering::SeqCst) > 0);
        let invalid =
            serde_json::from_value(json!({"name":"read", "arguments":{"path":42}})).unwrap();
        let error = super::admit(&invalid, None, &[], false, "cold-preflight", true).unwrap_err();
        assert_eq!(error.code, "invalid_request");
        assert_eq!(
            cortexkit_role_tool_provider::errors::invalid_request_field(&error),
            Some("path")
        );
        eprintln!(
            "admission_prepare_after_release_ms={} validators={}",
            preparation_elapsed.as_millis(),
            super::VALIDATORS_COMPILED.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn provider_admission_errors_keep_their_code_and_send_a_terminal() {
        for missing_actor in [true, false] {
            let (_dir, root) = test_support::test_root("provider-admission-error");
            let executor = Arc::new(Executor::new());
            if !missing_actor {
                executor.register_actor(root.clone(), test_support::test_ctx());
            }
            let (writer, mut replies) = mpsc::channel(8);
            let active = Arc::default();
            let frame =
                Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
            let mut meta = test_support::test_request_meta();
            if !missing_actor {
                meta.deadline =
                    queued_call::Deadline::from_envelope(Instant::now(), &json!({"deadline_ms":1}));
            }
            submit_provider_read(
                &writer,
                &frame,
                test_support::route_identity(&root, "preflight"),
                &executor,
                &active,
                &Arc::new(DispatchPathMetrics::new()),
                "tool.catalog",
                json!({}),
                PhaseTrace::new(Instant::now()),
                meta,
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reply.header.ty, FrameType::Error);
            assert_eq!(reply.header.corr, 7);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(
                body["code"],
                if missing_actor {
                    "actor_not_registered"
                } else {
                    "deadline_exceeded"
                },
                "{body}"
            );
            tokio::task::yield_now().await;
            assert!(active.lock().unwrap().is_empty());
            assert!(replies.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn started_metadata_keeps_reply_ownership_when_route_is_released() {
        let (_dir, root) = test_support::test_root("started-metadata");
        let executor = Executor::new();
        executor.register_actor(root.clone(), test_support::test_ctx());
        let active = Arc::default();
        let route = route_key(41, 1);
        let (entered, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let response = submit_active_tool_call(
            &executor,
            &active,
            route,
            7,
            None,
            root,
            Lane::ProviderMetadata,
            "metadata".into(),
            RouteDetachPolicy::RetainForReplay,
            "tool.catalog",
            test_support::test_request_meta(),
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(30));
                assert!(!crate::executor::current_job_cancelled());
                Response::success("metadata", json!({"answer":{}}))
            }),
        );
        running.await.unwrap();
        assert!(queued_call::release_route(
            &active,
            &executor,
            route,
            &PendingSubcResponses::default()
        )
        .is_empty());
        assert_eq!(
            apply_route_work_disposition(
                &active,
                &executor,
                route,
                RouteWorkDisposition::RetainStartedForReplay,
                "Goodbye"
            ),
            1
        );
        release.send(()).unwrap();
        assert!(response.await.unwrap().success);
        assert!(claim_active_tool_call(&active, route, 7));
        assert!(finish_active_tool_call(&active, route, 7));
    }

    #[tokio::test]
    async fn worker_catalog_survives_two_seconds_of_provider_contention_beside_a_writer() {
        let (_dir, root) = test_support::test_root("worker-catalog-contention");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), test_support::test_ctx());

        let hold_lane = |lane, name: &str| {
            let (entered, running) = oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let blocker = executor.submit_async(
                root.clone(),
                lane,
                name.into(),
                Box::new(move |_| {
                    let _ = entered.send(());
                    let _ = held.recv_timeout(Duration::from_secs(30));
                    Response::success("held", json!({}))
                }),
            );
            (running, release, blocker)
        };
        let (writing, release_writer, mut writer_job) = hold_lane(Lane::Mutating, "held-writer");
        tokio::time::timeout(Duration::from_secs(5), writing)
            .await
            .expect("writer started")
            .unwrap();
        let (serving_metadata, release_metadata, metadata_job) =
            hold_lane(Lane::ProviderMetadata, "held-metadata");
        tokio::time::timeout(Duration::from_secs(5), serving_metadata)
            .await
            .expect("provider work can start while the writer holds the actor epoch")
            .unwrap();

        let (writer, mut replies) = mpsc::channel(8);
        let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
        // Model three seconds of admission contention without sleeping.
        tokio::time::pause();
        submit_provider_read(
            &writer,
            &frame,
            test_support::route_identity(&root, "worker-preflight"),
            &executor,
            &Arc::default(),
            &Arc::new(DispatchPathMetrics::new()),
            "tool.catalog",
            json!({"preset":"worker"}),
            PhaseTrace::new(Instant::now() - Duration::from_secs(3)),
            test_support::test_request_meta(),
        )
        .await
        .unwrap();
        let premature = tokio::time::timeout(Duration::from_millis(100), replies.recv()).await;
        tokio::time::resume();
        if let Ok(reply) = premature {
            let reply = reply.expect("catalog reply sender should remain open");
            panic!(
                "catalog replied while the provider lane was held: {}",
                String::from_utf8_lossy(&reply.body)
            );
        }

        release_metadata.send(()).unwrap();
        assert!(metadata_job.await.unwrap().success);
        let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
            .await
            .expect("catalog should complete while the writer is still held")
            .unwrap();
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{body}");
        assert!(!body["tools"].as_array().unwrap().is_empty());
        assert!(writer_job.try_recv().is_err());
        release_writer.send(()).unwrap();
        assert!(writer_job.await.unwrap().success);
    }

    #[tokio::test]
    async fn queued_metadata_admission_budget_sends_a_terminal_without_waiting_for_the_lane() {
        let (_dir, root) = test_support::test_root("metadata-admission-timeout");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), test_support::test_ctx());
        let (entered, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let blocker = executor.submit_async(
            root.clone(),
            Lane::ProviderMetadata,
            "held-metadata".into(),
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(30));
                Response::success("held", json!({}))
            }),
        );
        running.await.unwrap();
        let active = Arc::default();
        for (operation, age, caller_expired, expected) in [
            ("role.describe", 2, false, "provider_busy"),
            ("tool.catalog", 5, false, "provider_busy"),
            ("tool.catalog", 0, true, "deadline_exceeded"),
        ] {
            let (writer, mut replies) = mpsc::channel(8);
            let frame =
                Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
            let received_at = Instant::now() - Duration::from_secs(age);
            let mut request = test_support::test_request_meta();
            if caller_expired {
                request.deadline =
                    queued_call::Deadline::from_envelope(received_at, &json!({"deadline_ms":1}));
            }
            tokio::time::pause();
            submit_provider_read(
                &writer,
                &frame,
                test_support::route_identity(&root, "preflight"),
                &executor,
                &active,
                &Arc::new(DispatchPathMetrics::new()),
                operation,
                json!({}),
                PhaseTrace::new(received_at),
                request,
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_millis(100), replies.recv()).await;
            tokio::time::resume();
            let reply = reply
                .expect("queued metadata must refuse at its own admission deadline")
                .unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{operation}");
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["code"], expected, "{operation}: {body}");
            tokio::task::yield_now().await;
            assert!(active.lock().unwrap().is_empty());
            assert!(replies.try_recv().is_err());
        }
        release.send(()).unwrap();
        assert!(blocker.await.unwrap().success);
    }

    #[cfg(test)]
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
}
