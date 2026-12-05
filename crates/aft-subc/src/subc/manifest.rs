//! Manifest, lane classification, and control-surface helpers exposed over subc.

use super::{
    json, Bindings, Concurrency, ConsumerRole, Flags, IdentityBinding, IdentityScope, Lane,
    LazyLock, ManagementOperation, ManagementOperationKind, ModuleManifest, Priority, ProviderRole,
    StorageBinding, StorageKind, StorageScope, Tool, TrustTier, Value,
    MODULE_CONTROL_OP_HEALTH_CHECK, PROTOCOL_VERSION,
};

pub(super) const FLOW_OPERATIONS: &[&str] = &[super::diagnostics_findings::OPERATION];
/// Management queries whose reply is a stream that ends only on cancel.
const SHELLS_STREAM_OPERATIONS: &[&str] = &["shells.watch", "shells.output"];

pub(super) fn is_bash_family_tool(name: &str) -> bool {
    name == "bash" || name == "powershell" || name.starts_with("bash_")
}

pub(super) fn is_subc_agent_core_tool(name: &str) -> bool {
    crate::subc_translate::supports_tool(name)
}

pub(crate) use crate::host_tool_names::{is_native_plumbing_call, is_subc_native_plumbing_tool};

pub(super) use aft_tools::command_lane_policy::command_lane_explicit;
pub(super) fn command_lane(command: &str) -> Lane {
    command_lane_explicit(command).unwrap_or(Lane::Mutating)
}

static SUBC_TOOL_SCHEMAS: LazyLock<serde_json::Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../subc_tool_schemas.json"))
        .unwrap_or_else(|e| panic!("subc_tool_schemas.json: {e}"))
});

/// JSON Schema extension key the generator
/// (`packages/opencode-plugin/src/subc-tool-schemas.ts`) puts on a property
/// that AFT's own plugins set and the model never should. The marker lives on
/// the property itself, so the generator is the only place that decides which
/// properties are consumer-only; the manifest strips every marked property
/// before serving, and the runtime still reads the values when a plugin sends
/// them.
const CONSUMER_ONLY_MARKER: &str = "x-aft-consumer-only";

fn is_consumer_only(property: &Value) -> bool {
    property.get(CONSUMER_ONLY_MARKER).and_then(Value::as_bool) == Some(true)
}

/// Enabled-only bash overrides are separate from the default artifacts, so
/// neither the default manifest nor a session without a remote policy advertises
/// an argument that it cannot use.
static SUBC_REMOTE_TOOL_SCHEMAS: LazyLock<serde_json::Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../subc_tool_remote_schemas.json"))
        .unwrap_or_else(|e| panic!("subc_tool_remote_schemas.json: {e}"))
});

/// The remote-enabled bash schema and description for a catalog preset.
/// Only sessions admitted with an enabled policy may select this override.
pub(super) fn remote_tool(preset: Option<&str>, name: &str) -> Option<(Value, Option<String>)> {
    let mut schema = SUBC_REMOTE_TOOL_SCHEMAS
        .get(preset.unwrap_or("head"))?
        .get(name)?
        .clone();
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    strip_consumer_only_properties(&mut schema);
    Some((schema, description))
}

/// Enabled-only `read`, `outline` and `zoom` schemas carrying the `ref`
/// (git revision) argument. Kept apart from the default artifacts for the
/// same reason as the remote bash overrides: a session whose
/// `revision_reads` is off must never be offered an argument it cannot use.
static SUBC_REVISION_TOOL_SCHEMAS: LazyLock<serde_json::Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../subc_tool_revision_schemas.json"))
        .unwrap_or_else(|e| panic!("subc_tool_revision_schemas.json: {e}"))
});

/// The schema and description `name` is served with in a session whose
/// `revision_reads` is on. No preset rewords these tools, so one override
/// serves every preset.
pub(super) fn revision_tool(name: &str) -> Option<(Value, Option<String>)> {
    let mut schema = SUBC_REVISION_TOOL_SCHEMAS.get(name)?.clone();
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    strip_consumer_only_properties(&mut schema);
    Some((schema, description))
}

/// Removes consumer-only properties (and their `required` entries) so a
/// consumer handing the catalog to a model does not invite it to set them.
fn strip_consumer_only_properties(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let mut removed = Vec::new();
    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        properties.retain(|name, property| {
            let keep = !is_consumer_only(property);
            if !keep {
                removed.push(name.clone());
            }
            keep
        });
    }
    if let Some(Value::Array(required)) = object.get_mut("required") {
        required.retain(|name| {
            name.as_str()
                .is_none_or(|name| !removed.iter().any(|removed| removed == name))
        });
    }
}

fn tool_schema(name: &str) -> Value {
    let mut schema = SUBC_TOOL_SCHEMAS.get(name).cloned().unwrap_or_else(|| {
        log::warn!(
            "subc build_manifest: missing embedded schema for tool {name:?}; using placeholder"
        );
        json!({ "type": "object" })
    });
    strip_consumer_only_properties(&mut schema);
    // The generated artifact keeps each tool's description at the schema root
    // because that is where `tool_description` reads it from. The manifest
    // already serves it as `Tool::description`; leaving a second copy in the
    // schema would double the description text a consumer hands a model.
    if let Some(object) = schema.as_object_mut() {
        object.remove("description");
    }
    schema
}

/// The generated description of `name`, with its references to other AFT
/// tools as the OpenCode plugin spells them (`aft_zoom`). The tool catalog
/// renders these for the exact tool set it serves.
pub(super) fn tool_description(name: &str) -> Option<String> {
    SUBC_TOOL_SCHEMAS
        .get(name)
        .and_then(|schema| schema.get("description"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The description the HELLO manifest serves for `name`. A consumer may take
/// any subset of the manifest's tools by name, so the text cannot count on a
/// sibling tool being offered beside it: references to other AFT tools are
/// dropped, and a reference to the tool itself takes its manifest name. The
/// tool catalog renders from the full text instead, because it knows exactly
/// which tools it serves.
fn manifest_tool_description(name: &str) -> Option<String> {
    let served = [name.to_string()];
    tool_description(name).map(|text| {
        if name == "bash" {
            render_bash_description(&text, &served)
        } else {
            super::tool_provider::resolve_tool_references(&text, &served)
        }
    })
}

/// Bash's generated description lists every possible companion. Remove only
/// the missing tool's clause or list entry, rather than the whole sentence.
pub(super) fn render_bash_description(text: &str, served: &[String]) -> String {
    let tool = |name: &str| {
        let bare = name.strip_prefix("aft_").unwrap_or(name);
        served.iter().find(|candidate| {
            candidate.as_str() == bare || candidate.strip_prefix("aft_") == Some(bare)
        })
    };
    let mut text = text.to_owned();
    if tool("bash_watch").is_none() {
        text = text
            .replace(" bash_watch is for a short remaining wait; for anything longer, keep working and let the reminder wake you.", "")
            .replace(", then wait on it with bash_watch before you report; never poll bash_status in a loop", "");
    } else if tool("bash_status").is_none() {
        text = text.replace("; never poll bash_status in a loop", "");
    }
    let pty = match (tool("bash_status").is_some(), tool("bash_write").is_some()) {
        (true, true) => "; drive them with bash_status and bash_write",
        (true, false) => "; inspect them with bash_status",
        (false, true) => "; drive them with bash_write",
        (false, false) => "",
    };
    text = text.replace("; drive them with bash_status and bash_write", pty);

    const SEARCH_RULE: &str = "Don't use bash to search or read code";
    static SEARCH_TOOLS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"([a-z_]+)( \([^)]*\))?").expect("bash search list pattern")
    });
    if let Some((before, after)) = text.split_once(SEARCH_RULE) {
        if let Some((list, rest)) = after.strip_prefix(": use ").and_then(|s| s.split_once('.')) {
            let mut rendered = format!("{before}{SEARCH_RULE}");
            let mut names = SEARCH_TOOLS
                .captures_iter(list)
                .filter_map(|entry| {
                    let name = tool(&entry[1])?;
                    let gloss = entry.get(2).map_or("", |m| m.as_str());
                    Some((name, gloss))
                })
                .peekable();
            let mut separator = ": use ";
            while let Some((name, gloss)) = names.next() {
                rendered.push_str(separator);
                rendered.push_str(name);
                rendered.push_str(gloss);
                separator = if tool("aft_outline") == Some(name)
                    && names
                        .peek()
                        .is_some_and(|(next, _)| Some(*next) == tool("aft_zoom"))
                {
                    " or "
                } else {
                    ", "
                };
            }
            rendered.push('.');
            rendered.push_str(rest);
            return rendered;
        }
    }
    text
}

/// Generated by the same generator as `subc_tool_schemas.json`
/// (`packages/opencode-plugin/src/subc-tool-schemas.ts`,
/// `buildSubcToolPresets`): per tool-provider catalog preset, the tool schemas
/// that preset serves in place of the base ones, plus the tools only it
/// serves. Kept apart from the base artifact so the base catalog, the HELLO
/// manifest and every legacy consumer stay byte-for-byte what they were.
static SUBC_TOOL_PRESETS: LazyLock<serde_json::Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../subc_tool_presets.json"))
        .unwrap_or_else(|e| panic!("subc_tool_presets.json: {e}"))
});

/// The schema (consumer-only properties stripped) and description that catalog
/// preset `preset` serves for `name`, when the preset overrides or adds it.
pub(super) fn preset_tool(preset: &str, name: &str) -> Option<(Value, Option<String>)> {
    let mut schema = SUBC_TOOL_PRESETS.get(preset)?.get(name)?.clone();
    let description = schema
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    strip_consumer_only_properties(&mut schema);
    Some((schema, description))
}

/// AFT's subc-mode capability manifest. It uses bare internal tool names
/// because the gateway adds any `aft_` prefix for agent-facing displays; AFT
/// schedules concurrent calls itself; the gateway runs AFT directly without a
/// sandbox. The manifest lists every tool an agent can call over subc.
pub fn build_manifest() -> ModuleManifest {
    build_manifest_for_host(crate::bash_background::powershell_available())
}

/// The capabilities AFT's manifest declares in `capabilities.provides`.
/// It exists for conformance harnesses, which must state what the module
/// promises before launching it.
#[doc(hidden)]
pub fn provided_capabilities() -> Vec<String> {
    build_manifest()
        .capabilities
        .map(|declared| declared.provides)
        .unwrap_or_default()
}

/// [`build_manifest`] minus every tool whose canonical name is in `disabled`,
/// so a consumer that builds its tool surface from the catalog never offers
/// them. The list
/// is the one read when the module connects; dispatch still refuses a disabled
/// tool that is called anyway.
pub(super) fn build_manifest_without(disabled: &[String]) -> ModuleManifest {
    filter_manifest_tools(build_manifest(), disabled)
}

/// Attach the provenance AFT declares on its HELLO. `None` (no launch nonce)
/// leaves the manifest without a provenance block, as before.
pub(super) fn declare_provenance(
    manifest: &mut ModuleManifest,
    provenance: Option<subc_protocol::manifest::ManifestProvenance>,
) {
    if provenance.is_some() {
        manifest.provenance = provenance;
    }
}

pub(super) fn filter_manifest_tools(
    mut manifest: ModuleManifest,
    disabled: &[String],
) -> ModuleManifest {
    for role in &mut manifest.provides {
        if let ProviderRole::ToolProvider { tools, .. } = role {
            tools.retain(|tool| crate::tool_gate::catalog_keeps(&tool.name, disabled));
        }
    }
    manifest
}

pub(crate) use crate::host_tool_names::{tool_call_is_mutating, tool_execution_mode};

/// Builds the manifest for a host where PowerShell is or is not runnable.
///
/// The `powershell` tool is advertised only when `pwsh` resolves, checked when
/// the catalog is served rather than baked into the generated schema artifact:
/// a model shown a tool that cannot run on the host will call it and fail. A
/// call that arrives anyway (the tool stays routable) is refused with an error
/// naming the fix rather than silently run under bash.
pub(super) fn build_manifest_for_host(powershell_available: bool) -> ModuleManifest {
    let tool = |name: &str| Tool {
        name: name.to_string(),
        description: manifest_tool_description(name),
        execution_mode: tool_execution_mode(name),
        schema: tool_schema(name),
    };
    // execution_mode keys on externally-observable side effects, NOT internal
    // ctx mutation: the readers warm AFT's own index/cache/symbol artifacts
    // (internal), not the user's workspace, so they are Pure. Bash is Mutating
    // because spawning a detached process changes external state, and edit/write
    // produce observable file writes. Unfenceable stays unused here because AFT
    // schedules bash internally and releases the Mutating worker after spawn.
    //
    // AFT registers not-ready: the daemon answers new route opens with
    // `module_warming` until `subc::readiness` flips it with a
    // `catalog.update { ready: true }`, which it always does within a fixed
    // budget. A daemon that predates the field ignores it and treats the
    // module as ready, which is the behaviour before readiness existed.
    //
    // `capabilities.provides` lists `tool-provider/v1` so agent startup can
    // discover AFT and build a worker's tool-fetch plan. Without that plan,
    // worker calls name no preset and use the default `head` agent catalog.
    //
    // `call-modes/v1` requests the bind mode and run deadline. AFT checks
    // each tool's modes and confirms a run scope has ended before killing
    // its processes.
    //
    // `session-notices/v1` lets a session runner start an idle session's run
    // with one of AFT's notices; only completions may do that (see
    // `tool_provider::SESSION_NOTICES`).
    //
    // `call-yield/v1` promises `tool.yield`: a runner may hand back a head's
    // waiting `bash` or `bash_watch` call when a person sends a message (see
    // `call_yield`).
    //
    // `worker-runs/v1` admits worker runs: codemode runs that carry
    // `on_behalf_of_agent` and no `agent_id`. Declaring it promises that AFT
    // runs such a call with only its worker's own access (see `codemode`) and
    // treats `on_behalf_of_agent` as attribution: it never acts as, asks for,
    // or hands out the tasks or handles of the attributed agent.
    //
    // `scope-on-behalf-of/v1` promises the same for every scope, not only
    // worker runs: `on_behalf_of_agent` is attribution and never authority.
    // Declaring it makes the daemon keep that field in AFT's bind stamps and
    // scope describe replies instead of stripping it. The Rich UI carrier needs
    // it to tell a session's own head from one working for another agent: a
    // carried head scope is trusted with head calls only when its stamp is
    // known to carry no `on_behalf_of_agent` (see `rich_ui::session`).
    //
    // `permissions/v1` lets the permissions pages list the person's saved
    // folder-access answers and revoke them, through Cingulate's
    // `permissions.list` and `permissions.revoke` calls (see `permissions`).
    // Nothing goes in `requires`.
    //
    // The builder leaves `self_signals` and `provenance` unset; `provenance`
    // is added at HELLO time by `declare_provenance`, because where the launch
    // nonce came from is a fact about the running process, not the build.
    //
    // `consumes` is descriptive:
    // the daemon doesn't read it. It lists the modules AFT opens routes to: the
    // fleet status holder always, and synapse only when it is the configured
    // embedding backend. The manifest is static, so the config-dependent synapse
    // route is declared unconditionally. Neither is a `capabilities.requires`
    // entry, because a required capability with no provider would hold AFT
    // not-ready.
    //
    // The Subconscious transport requires daemon 0.39 for project-free route
    // opens. The manifest's wire shape itself first required daemon 0.17.20.
    let mut manifest = ModuleManifest::builder("aft", env!("CARGO_PKG_VERSION"))
        // The desktop and the phone show this name for the module; without it
        // they fall back to the module id. The constant is trimmed display
        // text within the protocol's bounds, so the builder cannot refuse it.
        .display_name(Some("Agent Foundational Toolkit".to_string()))
        .expect("AFT's display name is valid display text")
        .module_name(Some("AFT".to_string()))
        .expect("AFT's module name is valid display text")
        .protocol_ver(PROTOCOL_VERSION)
        .trust_tier(Some(TrustTier::FirstParty))
        .ready(false)
        .capabilities(Some(subc_protocol::manifest::CapabilityDeclarations {
            provides: vec![
                cortexkit_role_tool_provider::CALL_KEEPALIVE_CAPABILITY.to_owned(),
                cortexkit_role_tool_provider::PROVIDES.to_string(),
                cortexkit_role_tool_provider::CALL_MODES_CAPABILITY.to_string(),
                "tool-views/v1".to_string(),
                super::tool_provider::SESSION_NOTICES.to_string(),
                super::scope_background_tasks::CAPABILITY.to_string(),
                super::call_yield::CALL_YIELD.to_string(),
                cortexkit_role_tool_provider::STOP_SESSION_V1.to_string(),
                cortexkit_role_tool_provider::HELD_RELEASE_V1.to_string(),
                subc_protocol::scope::FLOW_SCOPES_CAPABILITY.to_string(),
                subc_protocol::scope::WORKER_RUNS_CAPABILITY.to_string(),
                subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY.to_string(),
                subc_protocol::scope::SCOPE_WORKDIR_CAPABILITY.to_string(),
                crate::page_collect::CAPABILITY.to_string(),
                super::permissions::CAPABILITY.to_string(),
                super::shells::CAPABILITY.to_string(),
                // Ask the daemon to name, at route bind, the person's own app that opened
                // the route (Alfonso Desktop) when it trusts that build; the desktop's
                // operations are admitted only on routes it names.
                subc_protocol::peer::OPERATOR_APP_CAPABILITY.to_string(),
                // Core attaches plan facts to a provider's system-text item
                // only when this manifest list names the token; declaring it
                // in role.describe alone leaves core sending no facts.
                cortexkit_role_tool_provider::SYSTEM_TEXT_FACTS_V1.to_string(),
            ]
            .into_iter()
            .chain(super::rich_ui::notices::WRITER_CAPABILITY.map(str::to_owned))
            .collect(),
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        }))
        .provides(vec![
            ProviderRole::ToolProvider {
                tools: [
                    Some(tool("bash")),
                    powershell_available.then(|| tool("powershell")),
                ]
                .into_iter()
                .flatten()
                .chain([
                    tool("read"),
                    tool("write"),
                    tool("edit"),
                    tool("patch"),
                    tool("grep"),
                    tool("glob"),
                    tool("search"),
                    tool("outline"),
                    tool("zoom"),
                    tool("inspect"),
                    tool("callgraph"),
                    tool("conflicts"),
                    tool("ast_search"),
                    tool("ast_replace"),
                    tool("delete"),
                    tool("move"),
                    tool("import"),
                    tool("safety"),
                    // Companions for the task ids `bash`/`powershell` hand back
                    // (explicit background, PTY, promotion after the wait
                    // window, detach on restart). The bash reply text tells
                    // the model to call them, so a consumer that builds its
                    // tool surface from this catalog must be offered them.
                    // There is no `bash_watch` here: that waiting loop is
                    // implemented inside the OpenCode and Pi plugins, not by
                    // the module, and the catalog text does not mention it.
                    tool("bash_status"),
                    tool("bash_kill"),
                    tool("bash_write"),
                ])
                .collect(),
                identity_scope: vec![IdentityScope::Session, IdentityScope::Project],
                concurrency: Concurrency::ModuleManaged,
                emits_push: true,
                sub_supervises: true,
            },
            // subc-protocol defines management operations as a name plus a
            // Query/Mutate kind. Each operation carries its target in its request;
            // the management route itself is not bound to that target.
            ProviderRole::ManagementSurface {
                operations: vec![
                    ManagementOperation {
                        name: cortexkit_role_tool_display::DISPLAY_READ.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Read a retained display snapshot as the discovered display server.".into()),
                    },
                    ManagementOperation {
                        name: super::scope_background_tasks::OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::commands::bash_kill_scope::BASH_KILL_SCOPE_OPERATION
                            .to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::commands::health_digest::HEALTH_DIGEST_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: super::diagnostics_findings::OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: Some(
                            "Read AFT's recorded health findings without scheduling work."
                                .to_owned(),
                        ),
                    },
                    ManagementOperation {
                        name: crate::commands::memory_census::MEMORY_CENSUS_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: aft_tools::cli::doctor_index_pauses::OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Read the running AFT module's disk-full index pauses.".into()),
                    },
                    ManagementOperation {
                        name: crate::commands::writes_census::WRITES_CENSUS_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    // The gh shim's bot-write relay. It is plumbing, not an agent
                    // tool: the caller's per-command ticket is its only
                    // authority (see `crate::gh_shim_relay`).
                    ManagementOperation {
                        name: crate::gh_shim_relay::BOT_REQUEST_OPERATION.to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::gh_shim_relay::BINDINGS_READ_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::gh_shim_relay::SESSION_CONTEXT_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::gh_shim_relay::READ_REQUEST_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    // Operator-only early removal of undo backups (`aft backups
                    // purge`). The daemon owns live backup caches, so the purge
                    // runs here to change memory, disk and database together.
                    ManagementOperation {
                        name: crate::backup::purge::BACKUPS_PURGE_OPERATION.to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    },
                    // Core's page-bundle operations (`page-collect/v1`): read an
                    // HTML page and the files it names under one agent
                    // session's read policy into a private snapshot, read the
                    // snapshot back, and release it.
                    ManagementOperation {
                        name: crate::page_collect::COLLECT_OPERATION.to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::page_collect::READ_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: None,
                    },
                    ManagementOperation {
                        name: crate::page_collect::RELEASE_OPERATION.to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    },
                    // `permissions/v1`: the operator's permissions page lists
                    // saved folder-access answers and revokes them.
                    ManagementOperation {
                        name: super::permissions::LIST_OPERATION.to_string(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Lists the permissions agents were given and AFT saved, such as access to a folder.".into()),
                    },
                    ManagementOperation {
                        name: super::permissions::REVOKE_OPERATION.to_string(),
                        kind: ManagementOperationKind::Mutate,
                        description: Some("Removes one saved permission, so an agent has to ask again the next time it needs it.".into()),
                    },
                    ManagementOperation {
                        name: "shells.list".into(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Lists the commands agents are running on this computer, with the state of each.".into()),
                    },
                    ManagementOperation {
                        name: "shells.watch".into(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Sends an update whenever an agent's command starts, changes or ends.".into()),
                    },
                    ManagementOperation {
                        name: "shells.output".into(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Shows the output of one agent command as it runs, and how it ended.".into()),
                    },
                    ManagementOperation {
                        name: "aft.status".into(),
                        kind: ManagementOperationKind::Query,
                        description: Some("Shows whether AFT is running normally and how far its project indexes are built.".into()),
                    },
                ],
                config_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }),
                observability: Vec::new(),
                identity_scope: Vec::new(),
                // Explicitly the value the daemon assumes when this field is
                // absent: management calls keep the concurrent delivery they
                // received before the protocol could express the choice.
                concurrency: Concurrency::ModuleManaged,
            },
        ])
        .operation_title("shells.list", "List running commands")
        .expect("valid shells.list title")
        .operation_title("shells.watch", "Follow running commands")
        .expect("valid shells.watch title")
        .operation_title("shells.output", "Show a command's output")
        .expect("valid shells.output title")
        .operation_title("aft.status", "Show AFT's status")
        .expect("valid aft.status title")
        .operation_title(super::permissions::LIST_OPERATION, "List saved permissions")
        .expect("valid permissions.list title")
        .operation_title(
            super::permissions::REVOKE_OPERATION,
            "Remove a saved permission",
        )
        .expect("valid permissions.revoke title")
        .operation_requires("shells.output", vec!["shells.list".into()])
        .expect("shells.output depends on a declared operation")
        .operation_requires(
            super::permissions::REVOKE_OPERATION,
            vec![super::permissions::LIST_OPERATION.into()],
        )
        .expect("permissions.revoke depends on a declared operation")
        // shells/v1's watch and output replies are streams that stay open
        // until the caller cancels. Declaring them as watches lets the daemon
        // catalog say so, and Callosum relays a phone subscription only to an
        // operation declared this way.
        .operation_delivery(
            SHELLS_STREAM_OPERATIONS
                .iter()
                .map(|op| ((*op).to_owned(), subc_protocol::manifest::OperationDelivery::Watch))
                .collect(),
        )
        .flow_operations(Some(
            FLOW_OPERATIONS.iter().map(|op| (*op).to_owned()).collect(),
        ))
        .bindings(Some(Bindings {
            storage: StorageBinding {
                kind: StorageKind::Sqlite,
                scope: StorageScope::Project,
                owns_schema: true,
            },
            vault_grants: Vec::new(),
            identity: IdentityBinding {
                requires: vec![IdentityScope::Project],
                optional: vec![IdentityScope::Session],
            },
        }))
        .consumes(vec![
            ConsumerRole::ServiceClient {
                of: vec![crate::access_policy::prefrontal::MODULE_ID.to_string()],
            },
            ConsumerRole::ServiceClient {
                of: vec!["synapse".to_string()],
            },
        ])
        .build();
    if crate::agent_data::CATALOG_ENABLED {
        if let Some(capabilities) = &mut manifest.capabilities {
            capabilities
                .provides
                .push(cortexkit_role_agent_data::PROVIDES.to_string());
        }
        manifest.provides.push(serde_json::from_value(json!({
            "role":"internal_service", "service_id":cortexkit_role_agent_data::SERVICE_ID,
            "transport":"bulk", "agent_facing":false, "operations":cortexkit_role_agent_data::REQUIRED_OPS,
        })).expect("the published agent-data internal-service declaration is valid"));
    }
    manifest
}

pub(super) fn control_ops() -> Option<Vec<String>> {
    Some(vec![
        "route.bind".to_string(),
        "route.status".to_string(),
        MODULE_CONTROL_OP_HEALTH_CHECK.to_string(),
    ])
}

pub(super) fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

#[cfg(feature = "test-hooks")]
pub(super) mod provider_test {
    use super::*;

    pub static SUBC_TOOL_SCHEMAS: &LazyLock<serde_json::Map<String, Value>> =
        &super::SUBC_TOOL_SCHEMAS;
    pub static SUBC_REVISION_TOOL_SCHEMAS: &LazyLock<serde_json::Map<String, Value>> =
        &super::SUBC_REVISION_TOOL_SCHEMAS;
    pub static SUBC_TOOL_PRESETS: &LazyLock<serde_json::Map<String, Value>> =
        &super::SUBC_TOOL_PRESETS;
    pub const CONSUMER_ONLY_MARKER: &str = super::CONSUMER_ONLY_MARKER;

    pub const FLOW_OPERATIONS: &[&str] = super::FLOW_OPERATIONS;
    pub use crate::host_tool_names::{is_native_plumbing_call, is_subc_native_plumbing_tool};
    pub use aft_tools::command_lane_policy::command_lane_explicit;

    pub fn is_subc_agent_core_tool(name: &str) -> bool {
        super::is_subc_agent_core_tool(name)
    }
    pub fn command_lane(name: &str) -> Lane {
        super::command_lane(name)
    }
    pub fn is_consumer_only(property: &Value) -> bool {
        super::is_consumer_only(property)
    }
    pub fn remote_tool(preset: Option<&str>, name: &str) -> Option<(Value, Option<String>)> {
        super::remote_tool(preset, name)
    }
    pub fn revision_tool(name: &str) -> Option<(Value, Option<String>)> {
        super::revision_tool(name)
    }
    pub fn tool_schema(name: &str) -> Value {
        super::tool_schema(name)
    }
    pub fn manifest_tool_description(name: &str) -> Option<String> {
        super::manifest_tool_description(name)
    }
    pub fn build_manifest_for_host(powershell_available: bool) -> ModuleManifest {
        super::build_manifest_for_host(powershell_available)
    }
    pub fn control_ops() -> Option<Vec<String>> {
        super::control_ops()
    }
}
