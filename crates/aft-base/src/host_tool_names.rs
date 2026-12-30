//! The names a host registers AFT's tools under, for use in reply text.
//!
//! The engine renders reply text that tells the agent which tool to call next
//! ("Prefer `read` tool over bash.", "use apply_patch for this destructive
//! change"). Runners use `bash` and `patch`. OpenCode 1 uses `bash` and
//! `apply_patch`; OpenCode 2 uses `shell` and `patch` for its native timeline.
//!
//! The names belong to the caller, not to the project: one engine process (the
//! subc daemon's module, or a standalone bridge) serves every head and session
//! bound to a root, and an OpenCode 1 head, an OpenCode 2 session and a Pi
//! session can all be bound to the same root at once. So the names travel on
//! each request, in the `host_tool_names` envelope field beside `session_id`
//! and `worker_session`, set by the plugin and never taken from the agent's
//! arguments. A request without the field gets the default names, so every
//! host that does not send it renders exactly the text it always did.

use std::{cell::Cell, marker::PhantomData, rc::Rc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The default names, used by every host that does not say otherwise.
pub const DEFAULT_SHELL_TOOL: &str = "bash";
pub const DEFAULT_PATCH_TOOL: &str = "apply_patch";

/// Spelling of AFT tool IDs in the caller's catalog, independent of how a call
/// was routed (a runner can still call an old alias).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyToolNames {
    #[default]
    Plugin,
    Bare,
}

thread_local! {
    static REPLY_TOOL_NAMES: Cell<ReplyToolNames> = const { Cell::new(ReplyToolNames::Plugin) };
}

impl ReplyToolNames {
    /// Capture the spelling when handing off work that belongs to this request.
    pub fn current() -> Self {
        REPLY_TOOL_NAMES.get()
    }

    /// Use these names while translating, executing or rendering a request.
    pub fn enter(self) -> ReplyToolNameScope {
        ReplyToolNameScope(REPLY_TOOL_NAMES.replace(self), PhantomData)
    }

    pub fn name(self, canonical: &str) -> &str {
        match self {
            Self::Plugin => canonical,
            Self::Bare => match canonical {
                "apply_patch" => "patch",
                "ast_grep_search" => "ast_search",
                "ast_grep_replace" => "ast_replace",
                other => other.strip_prefix("aft_").unwrap_or(other),
            },
        }
    }
}

/// Restores the previous catalog on the same thread, including on early return.
pub struct ReplyToolNameScope(ReplyToolNames, PhantomData<Rc<()>>);

impl Drop for ReplyToolNameScope {
    fn drop(&mut self) {
        REPLY_TOOL_NAMES.set(self.0);
    }
}

/// Spell a canonical AFT ID for request-owned prose, not for routing or data.
/// Without a request scope, keep the plugin spelling.
pub fn reply_tool_name(canonical: &str) -> &str {
    ReplyToolNames::current().name(canonical)
}

/// A tool name suitable for a recommendation, if the caller has that tool.
pub fn offered_reply_name(canonical: &str) -> Option<&str> {
    crate::tool_gate::reply_tool_available(canonical).then(|| reply_tool_name(canonical))
}

/// A clause containing a tool recommendation, or nothing if it cannot be used.
pub fn reply_tool_hint(canonical: &str, before: &str, after: &str) -> String {
    offered_reply_name(canonical).map_or_else(String::new, |tool| format!("{before}{tool}{after}"))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn for_each_reply_catalog(mut check: impl FnMut(&str, bool)) {
    for (catalog, names, bare) in [
        ("head", ReplyToolNames::Bare, true),
        ("plugin", ReplyToolNames::Plugin, false),
        ("worker", ReplyToolNames::Bare, true),
    ] {
        let _names = names.enter();
        check(catalog, bare);
    }
}

/// Host-facing names for AFT's command tool (engine command `bash`) and patch
/// tool (engine command `apply_patch`). Only reply text uses them; the engine
/// commands keep their own names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostToolNames {
    pub bash: String,
    pub apply_patch: String,
}

impl Default for HostToolNames {
    fn default() -> Self {
        Self {
            bash: DEFAULT_SHELL_TOOL.to_string(),
            apply_patch: DEFAULT_PATCH_TOOL.to_string(),
        }
    }
}

/// Whether `name` is a tool name OpenCode 1 and 2 accept for a registration:
/// at most 64 characters, an ASCII letter first, then ASCII letters, digits,
/// `_` or `-`.
fn valid_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Request envelope field that carries the caller's tool names; see the
/// module documentation.
pub const HOST_TOOL_NAMES_FIELD: &str = "host_tool_names";

impl HostToolNames {
    /// Tool names on versioned runner routes, regardless of the caller's pin.
    pub fn runner() -> Self {
        Self {
            apply_patch: "patch".into(),
            ..Self::default()
        }
    }

    /// Parse the `host_tool_names` envelope field of one request.
    ///
    /// Absent means the default names. The field is an object whose keys are
    /// the engine command names (`bash`, `apply_patch`); a key it leaves out
    /// keeps that tool's default name. Any other key, a non-string value, or
    /// a name the hosts would refuse to register is an error.
    pub fn from_request_field(value: Option<&Value>) -> Result<Self, String> {
        let mut names = Self::default();
        let Some(value) = value else {
            return Ok(names);
        };
        let Some(object) = value.as_object() else {
            return Err("host_tool_names must be an object".to_string());
        };
        for (key, entry) in object {
            let slot = match key.as_str() {
                "bash" => &mut names.bash,
                "apply_patch" => &mut names.apply_patch,
                other => {
                    return Err(format!(
                        "host_tool_names has unknown key `{other}`; expected `bash` or `apply_patch`"
                    ));
                }
            };
            let Some(name) = entry.as_str() else {
                return Err(format!("host_tool_names.{key} must be a string"));
            };
            if !valid_tool_name(name) {
                return Err(format!(
                    "host_tool_names.{key} is not a valid tool name: {name:?}"
                ));
            }
            *slot = name.to_string();
        }
        Ok(names)
    }

    /// The name the agent calls AFT's command tool by.
    pub fn shell(&self) -> &str {
        &self.bash
    }

    /// The name the agent calls AFT's patch tool by.
    pub fn patch(&self) -> &str {
        &self.apply_patch
    }

    /// Rewrite the hashline steering sentences that tell the agent to fall back
    /// to the patch tool, so they name the tool the host registered.
    ///
    /// The steering text is a fixed table shared with the transport contract,
    /// so it is rendered with the default name and renamed here, at the one
    /// place a rejection becomes a reply. Only the phrase "use apply_patch" is
    /// a reference to the tool; the rest of the sentence is left untouched.
    pub fn name_patch_tool_in(&self, text: &str) -> String {
        if self.apply_patch == DEFAULT_PATCH_TOOL {
            return text.to_string();
        }
        text.replace(
            &format!("use {DEFAULT_PATCH_TOOL}"),
            &format!("use {}", self.apply_patch),
        )
    }
}

pub fn supports_tool(bare_name: &str) -> bool {
    matches!(
        bare_name,
        "bash"
            | "powershell"
            | "status"
            | "read"
            | "write"
            | "edit"
            | "patch"
            | "apply_patch"
            | "grep"
            | "glob"
            | "search"
            | "outline"
            | "zoom"
            | "inspect"
            | "callgraph"
            | "conflicts"
            | "ast_search"
            | "ast_replace"
            | "delete"
            | "move"
            | "import"
            | "safety"
            | "bash_status"
            | "bash_kill"
            | "bash_write"
            | "bash_watch"
    )
}

/// Classifies native requests from the stdin loop and internal callers.
/// This list does not admit any name on a service route.
fn is_native_plumbing_command(name: &str) -> bool {
    matches!(
        name,
        "bash_abort_inflight"
            | "bash_status"
            | "bash_drain_completions"
            | "bash_ack_completions"
            | "undo_preview"
            | "checkpoint_paths"
            | "safety_purge_paths"
            | "bash_kill"
            | "bash_write"
            | "bash_notify"
            | "bash_unnotify"
            | "bash_wait_detach"
            | "bash_regex_match"
            | "bash_artifact_owned"
            | "outside_grant_covers"
            | "bash_owned_tasks"
            | "inspect_tier2_run"
            | "hashline_preflight"
    )
}

/// Is this particular call the plugins' own background plumbing rather than an
/// agent's tool call? Used to keep slow plumbing calls out of the warning log.
///
/// Names only on the plumbing allowlist are always plumbing. `bash_status`,
/// `bash_kill` and `bash_write` are on both lists, so for them the arguments
/// decide: an agent's call through the tool catalog is spelled with the
/// catalog's required camelCase `taskId` (see `translate_bash_task_tool`),
/// while the plugins' native calls use the snake_case `task_id`. The request
/// carries no other marker of who sent it.
pub fn is_native_plumbing_call(name: &str, arguments: &Value) -> bool {
    if !is_native_plumbing_command(name) {
        return false;
    }
    if !supports_tool(name) {
        return true;
    }
    let has_catalog_task_id = |value: &Value| value.get("taskId").is_some();
    let agent_spelled =
        has_catalog_task_id(arguments) || arguments.get("params").is_some_and(has_catalog_task_id);
    !agent_spelled
}

use subc_protocol::manifest::ExecutionMode;

/// Classify externally observable effects, not AFT's internal cache/index writes.
/// The catalog conservatively classifies tools; individual calls can narrow that
/// classification when their operation is explicitly read-only.
pub fn tool_execution_mode(name: &str) -> ExecutionMode {
    match crate::tool_gate::canonical_tool_name(name).unwrap_or(name) {
        "bash" | "powershell" | "write" | "edit" | "patch" | "apply_patch" | "ast_grep_replace"
        | "aft_delete" | "aft_move" | "aft_safety" | "bash_status" | "bash_kill" | "bash_write" => {
            ExecutionMode::Mutating
        }
        _ => ExecutionMode::Pure,
    }
}

pub fn tool_call_is_mutating(name: &str, args: &Value) -> bool {
    match crate::tool_gate::canonical_tool_name(name) {
        Some("bash_status") => args
            .get("params")
            .unwrap_or(args)
            .get("extend_timeout")
            .is_some_and(|value| !value.is_null()),
        Some("aft_safety") if matches!(args["op"].as_str(), Some("history" | "list")) => false,
        Some("ast_grep_replace") if args["dryRun"].as_bool() == Some(true) => false,
        _ => tool_execution_mode(name) == ExecutionMode::Mutating,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absent_parameter_keeps_the_default_names() {
        let names = HostToolNames::from_request_field(None).unwrap();
        assert_eq!(names.shell(), "bash");
        assert_eq!(names.patch(), "apply_patch");
    }

    #[test]
    fn opencode_2_names_are_accepted() {
        let names = HostToolNames::from_request_field(Some(
            &json!({"bash": "shell", "apply_patch": "patch"}),
        ))
        .unwrap();
        assert_eq!(names.shell(), "shell");
        assert_eq!(names.patch(), "patch");
    }

    #[test]
    fn a_missing_key_keeps_that_tools_default() {
        let names = HostToolNames::from_request_field(Some(&json!({"bash": "shell"}))).unwrap();
        assert_eq!(names.shell(), "shell");
        assert_eq!(names.patch(), "apply_patch");
    }

    #[test]
    fn malformed_parameters_are_refused() {
        for bad in [
            json!("shell"),
            json!({"shell": "shell"}),
            json!({"bash": 1}),
            json!({"bash": ""}),
            json!({"bash": "has space"}),
            json!({"bash": "9lives"}),
        ] {
            assert!(
                HostToolNames::from_request_field(Some(&bad)).is_err(),
                "{bad} should be refused"
            );
        }
    }

    fn request(params: serde_json::Value) -> crate::protocol::RawRequest {
        serde_json::from_value(params).expect("raw request")
    }

    #[test]
    fn a_request_reads_its_own_envelope_field() {
        let names = json!({"bash": "shell", "apply_patch": "patch"});
        let top = request(json!({"id": "1", "command": "bash", "host_tool_names": names}));
        assert_eq!(top.host_tool_names().shell(), "shell");
        assert!(top.sent_host_tool_names().is_some());
        // The bridge nests a bash request's arguments under `params`.
        let nested =
            request(json!({"id": "2", "command": "bash", "params": {"host_tool_names": names}}));
        assert_eq!(nested.host_tool_names().patch(), "patch");
        let absent = request(json!({"id": "3", "command": "bash"}));
        assert_eq!(absent.host_tool_names(), HostToolNames::default());
        assert!(absent.sent_host_tool_names().is_none());
        // A bad value only changes wording, so it falls back instead of failing.
        let bad = request(json!({"id": "4", "command": "bash", "host_tool_names": "shell"}));
        assert_eq!(bad.host_tool_names(), HostToolNames::default());
    }

    #[test]
    fn patch_steering_is_renamed_only_for_a_non_default_name() {
        let steer = "use apply_patch or another available non-hashline edit surface";
        assert_eq!(HostToolNames::default().name_patch_tool_in(steer), steer);
        let v2 = HostToolNames {
            bash: "shell".into(),
            apply_patch: "patch".into(),
        };
        assert_eq!(
            v2.name_patch_tool_in(steer),
            "use patch or another available non-hashline edit surface"
        );
    }
}
