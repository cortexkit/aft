//! Dispatch-time enforcement of `disabled_tools`.
//!
//! The plugins honour `disabled_tools` by not registering a disabled tool, but
//! any other consumer of the tool catalog (a subc route, a standalone
//! `tool_call`) could still call it. This module is the engine-side guarantee:
//! an agent tool call whose tool is disabled is refused with `tool_disabled`
//! before it translates, dispatches, asks for permission or takes a backup.
//!
//! `disabled_tools` is a connect-time setting, like the plugins' registration:
//! callers decide from the list resolved when the session connected (the
//! configure snapshot, or a subc route's bind snapshot). Editing `aft.jsonc`
//! mid-session changes nothing until the next connect, so the refusals always
//! agree with the tool descriptions the session was given.

use std::{cell::RefCell, marker::PhantomData, rc::Rc, sync::Arc};

use serde_json::{json, Value};

use crate::protocol::Response;

/// Error code of a refused call to a disabled tool.
pub const TOOL_DISABLED_CODE: &str = "tool_disabled";

/// The canonical `disabled_tools` name of the tool a call named `call_name`
/// reaches, or `None` when the name is not an agent tool.
///
/// Callers use the subc catalog's bare names (`delete`, `outline`,
/// `ast_search`, the host names `read`, `bash`, ...), sometimes with an
/// `aft_` prefix (`aft_inspect`, and the historical `aft_read` family listed
/// in [`crate::feature_config::LEGACY_TOOL_ALIASES`]). `disabled_tools`
/// spells the same tools with [`crate::feature_config::CANONICAL_TOOLS`]
/// names. The bare-to-canonical pairs below are the ones the plugins register
/// (for example OpenCode's `ast_grep_search` tool calls `ast_search`).
///
/// `powershell` is not a canonical tool but Pi registers it under its own
/// name, so that name disables it. `bash` and `powershell` are independent:
/// disabling one leaves the other available.
pub fn canonical_tool_name(call_name: &str) -> Option<&'static str> {
    let bare = call_name.strip_prefix("aft_").unwrap_or(call_name);
    Some(match bare {
        "read" => "read",
        "write" => "write",
        "edit" => "edit",
        "patch" | "apply_patch" => "apply_patch",
        "grep" => "grep",
        "glob" => "glob",
        "bash" => "bash",
        "powershell" => "powershell",
        "bash_status" => "bash_status",
        "bash_kill" => "bash_kill",
        "bash_write" => "bash_write",
        "bash_watch" => "bash_watch",
        "ast_search" | "ast_grep_search" => "ast_grep_search",
        "ast_replace" | "ast_grep_replace" => "ast_grep_replace",
        "callgraph" => "aft_callgraph",
        "conflicts" => "aft_conflicts",
        "delete" => "aft_delete",
        "inspect" => "aft_inspect",
        "move" => "aft_move",
        "outline" => "aft_outline",
        "safety" => "aft_safety",
        "search" => "aft_search",
        "zoom" => "aft_zoom",
        _ => return None,
    })
}

/// The canonical name that gates this particular call, or `None` when the
/// call is never refused.
///
/// `bash_status`, `bash_kill` and `bash_write` are both agent tools and the
/// plugins' own background-task plumbing. Only the agent's call (catalog
/// spelling, see [`crate::host_tool_names::is_native_plumbing_call`]) is gated; the
/// plugins' native calls, and every other plumbing command such as
/// `bash_drain_completions`, always go through.
pub fn gating_name(call_name: &str, arguments: &Value) -> Option<&'static str> {
    let canonical = canonical_tool_name(call_name)?;
    let bare = call_name.strip_prefix("aft_").unwrap_or(call_name);
    if crate::host_tool_names::is_native_plumbing_call(bare, arguments) {
        return None;
    }
    Some(canonical)
}

/// Build the refusal for `call_name` if its tool is in `disabled`.
pub fn refusal(
    request_id: &str,
    call_name: &str,
    arguments: &Value,
    disabled: &[String],
) -> Option<Response> {
    let tool = gating_name(call_name, arguments)?;
    refusal_for_tool(request_id, call_name, tool, disabled)
}

/// v1 checks the requested name regardless of task_id/taskId argument spelling.
/// Legacy plugin task polling may bypass disables; v1 agent calls never do.
pub fn refusal_by_name(request_id: &str, call_name: &str, disabled: &[String]) -> Option<Response> {
    refusal_for_tool(
        request_id,
        call_name,
        canonical_tool_name(call_name)?,
        disabled,
    )
}

fn refusal_for_tool(
    request_id: &str,
    call_name: &str,
    tool: &str,
    disabled: &[String],
) -> Option<Response> {
    if !disabled.iter().any(|name| name == tool) {
        return None;
    }
    let public_name = if call_name == "patch" {
        call_name
    } else {
        tool
    };
    let reply_name = crate::host_tool_names::reply_tool_name(public_name);
    let message = format!(
        "`{reply_name}` is disabled for this session. Use an available tool or ask the person to enable it and reconnect the session."
    );
    Some(Response::error_with_data(
        request_id,
        TOOL_DISABLED_CODE,
        message,
        json!({ "tool": public_name }),
    ))
}

/// Whether a catalog entry named `catalog_name` stays advertised under
/// `disabled`.
pub fn catalog_keeps(catalog_name: &str, disabled: &[String]) -> bool {
    canonical_tool_name(catalog_name).is_none_or(|tool| !disabled.iter().any(|name| name == tool))
}

/// A session's tool availability for reply prose. Unlike the configured
/// disables, a call's unoffered tools must never participate in admission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyToolAvailability {
    disabled: Arc<Vec<String>>,
    not_offered: Arc<Vec<String>>,
}

impl ReplyToolAvailability {
    pub fn new(disabled: Arc<Vec<String>>, not_offered: Vec<String>) -> Self {
        Self {
            disabled,
            not_offered: Arc::new(not_offered),
        }
    }

    pub fn configured(disabled: Vec<String>) -> Self {
        Self::new(Arc::new(disabled), Vec::new())
    }

    pub fn offers(&self, name: &str) -> bool {
        let canonical = canonical_tool_name(name).unwrap_or(name);
        catalog_keeps(name, &self.disabled) && !self.not_offered.iter().any(|n| n == canonical)
    }

    /// Capture the current request's policy when handing work to another thread.
    pub fn current() -> Option<Self> {
        REPLY_AVAILABILITY
            .with(|value| value.borrow().clone())
            .or_else(|| {
                ASYNC_REPLY_AVAILABILITY
                    .try_with(Clone::clone)
                    .ok()
                    .flatten()
            })
    }

    pub fn enter(&self) -> ReplyToolAvailabilityScope {
        ReplyToolAvailabilityScope(REPLY_AVAILABILITY.replace(Some(self.clone())), PhantomData)
    }

    /// Carry reply availability across awaits without leaving it on a worker thread.
    pub async fn scope<T>(
        availability: Option<Self>,
        future: impl std::future::Future<Output = T>,
    ) -> T {
        ASYNC_REPLY_AVAILABILITY.scope(availability, future).await
    }
}

thread_local! {
    static REPLY_AVAILABILITY: RefCell<Option<ReplyToolAvailability>> = const { RefCell::new(None) };
}

tokio::task_local! {
    static ASYNC_REPLY_AVAILABILITY: Option<ReplyToolAvailability>;
}

/// Restores the previous request's availability; do not hold across an await.
pub struct ReplyToolAvailabilityScope(Option<ReplyToolAvailability>, PhantomData<Rc<()>>);

impl Drop for ReplyToolAvailabilityScope {
    fn drop(&mut self) {
        REPLY_AVAILABILITY.replace(self.0.take());
    }
}

pub fn reply_tool_available(name: &str) -> bool {
    reply_tool_available_with(name, || true)
}

pub fn reply_available(name: &str, disabled: &[String]) -> bool {
    reply_tool_available_with(name, || catalog_keeps(name, disabled))
}

/// Keep an optional piece of reply prose only if its tool is available.
pub fn reply_hint<'a>(name: &str, hint: &'a str) -> &'a str {
    if reply_tool_available(name) {
        hint
    } else {
        ""
    }
}

pub fn reply_tool_available_with(name: &str, when_unscoped: impl FnOnce() -> bool) -> bool {
    REPLY_AVAILABILITY
        .with(|value| value.borrow().as_ref().map(|tools| tools.offers(name)))
        .or_else(|| {
            ASYNC_REPLY_AVAILABILITY
                .try_with(|tools| tools.as_ref().map(|tools| tools.offers(name)))
                .ok()
                .flatten()
        })
        .unwrap_or_else(when_unscoped)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn reply_availability_is_local_to_each_async_reply() {
        use super::*;
        let both_started = tokio::sync::Barrier::new(2);
        let reply = |disabled: &str| ReplyToolAvailability::configured(vec![disabled.into()]);
        let (first, second) = tokio::join!(
            ReplyToolAvailability::scope(Some(reply("bash_status")), async {
                both_started.wait().await;
                (
                    reply_tool_available("bash_status"),
                    reply_tool_available("bash_kill"),
                )
            }),
            ReplyToolAvailability::scope(Some(reply("bash_kill")), async {
                both_started.wait().await;
                (
                    reply_tool_available("bash_status"),
                    reply_tool_available("bash_kill"),
                )
            }),
        );
        assert_eq!(first, (false, true));
        assert_eq!(second, (true, false));
        assert!(reply_tool_available("bash_status"));
        assert!(reply_tool_available("bash_kill"));
    }
    #[test]
    fn reply_availability_combines_route_disables_and_call_metadata() {
        use super::*;
        let availability = ReplyToolAvailability::new(
            Arc::new(vec!["aft_search".into(), "bash".into()]),
            vec!["aft_zoom".into(), "apply_patch".into()],
        );
        assert!(reply_tool_available("zoom"));
        let scope = availability.enter();
        for unavailable in [
            "search",
            "aft_search",
            "bash",
            "zoom",
            "aft_zoom",
            "patch",
            "apply_patch",
        ] {
            assert!(!reply_tool_available(unavailable), "{unavailable}");
        }
        assert!(reply_tool_available("read"));
        assert!(reply_tool_available("powershell"));
        let nested = ReplyToolAvailability::default().enter();
        assert!(reply_tool_available("zoom"));
        drop(nested);
        assert!(!reply_tool_available("zoom"));
        assert!(refusal_by_name("r", "zoom", &[]).is_none());
        drop(scope);
        assert!(reply_tool_available("zoom"));
    }
    #[test]
    fn reply_catalog_disabled_name_changes_the_message_only() {
        crate::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let reply =
                super::refusal("1", "zoom", &serde_json::json!({}), &["aft_zoom".into()]).unwrap();
            let name = if bare { "zoom" } else { "aft_zoom" };
            assert_eq!(reply.data["message"], format!("`{name}` is disabled for this session. Use an available tool or ask the person to enable it and reconnect the session."), "{catalog}");
            assert_eq!(reply.data["tool"], "aft_zoom", "{catalog}");
        });
    }

    use super::*;

    fn disabled(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn every_catalog_and_legacy_name_maps_to_a_canonical_tool() {
        for (call, canonical) in [
            ("read", "read"),
            ("aft_read", "read"),
            ("write", "write"),
            ("aft_write", "write"),
            ("edit", "edit"),
            ("aft_edit", "edit"),
            ("patch", "apply_patch"),
            ("apply_patch", "apply_patch"),
            ("aft_apply_patch", "apply_patch"),
            ("grep", "grep"),
            ("aft_grep", "grep"),
            ("glob", "glob"),
            ("aft_glob", "glob"),
            ("bash", "bash"),
            ("aft_bash", "bash"),
            ("delete", "aft_delete"),
            ("aft_delete", "aft_delete"),
            ("move", "aft_move"),
            ("aft_move", "aft_move"),
            ("inspect", "aft_inspect"),
            ("aft_inspect", "aft_inspect"),
            ("ast_search", "ast_grep_search"),
            ("ast_grep_search", "ast_grep_search"),
            ("ast_replace", "ast_grep_replace"),
            ("outline", "aft_outline"),
            ("zoom", "aft_zoom"),
            ("search", "aft_search"),
            ("safety", "aft_safety"),
            ("callgraph", "aft_callgraph"),
            ("conflicts", "aft_conflicts"),
            ("bash_status", "bash_status"),
            ("bash_kill", "bash_kill"),
            ("bash_write", "bash_write"),
        ] {
            assert_eq!(canonical_tool_name(call), Some(canonical), "{call}");
            assert!(
                crate::feature_config::is_known_tool(canonical),
                "{canonical} must be a canonical tool name"
            );
        }
        // Every legacy alias the config accepts resolves the same way here.
        for (alias, canonical) in crate::feature_config::LEGACY_TOOL_ALIASES {
            assert_eq!(canonical_tool_name(alias), Some(canonical));
        }
        // Every canonical tool is reachable by its own name.
        for canonical in crate::feature_config::CANONICAL_TOOLS {
            assert_eq!(canonical_tool_name(canonical), Some(canonical));
        }
    }

    #[test]
    fn plumbing_is_never_gated() {
        for name in [
            "bash_drain_completions",
            "bash_ack_completions",
            "undo_preview",
            "checkpoint_paths",
            "safety_purge_paths",
            "hashline_preflight",
            "inspect_tier2_run",
            "status",
        ] {
            assert_eq!(gating_name(name, &json!({})), None, "{name}");
        }
        // Native snake_case companion calls are the plugins' plumbing.
        assert_eq!(gating_name("bash_status", &json!({ "task_id": "t" })), None);
        // The catalog-style `taskId` argument marks an agent call; the plugins'
        // native plumbing uses `task_id`.
        assert_eq!(
            gating_name("bash_status", &json!({ "taskId": "t" })),
            Some("bash_status")
        );
    }

    #[test]
    fn bash_and_powershell_are_independent() {
        let args = json!({ "command": "true" });
        assert!(refusal("r", "powershell", &args, &disabled(&["bash"])).is_none());
        assert!(refusal("r", "bash", &args, &disabled(&["powershell"])).is_none());
        assert!(refusal("r", "powershell", &args, &disabled(&["powershell"])).is_some());
        // A companion is refused by its own name only.
        assert!(refusal(
            "r",
            "bash_kill",
            &json!({ "taskId": "t" }),
            &disabled(&["bash"])
        )
        .is_none());
        assert!(catalog_keeps("powershell", &disabled(&["bash"])));
        assert!(!catalog_keeps("bash", &disabled(&["bash"])));
    }

    #[test]
    fn refusal_is_named_and_says_how_to_enable() {
        let refusal = refusal(
            "r1",
            "aft_delete",
            &json!({ "files": ["x"] }),
            &disabled(&["aft_delete"]),
        )
        .expect("disabled tool is refused");
        assert!(!refusal.success);
        assert_eq!(refusal.data["code"], TOOL_DISABLED_CODE);
        assert_eq!(refusal.data["tool"], "aft_delete");
        let message = refusal.data["message"].as_str().unwrap();
        assert_eq!(message, "`aft_delete` is disabled for this session. Use an available tool or ask the person to enable it and reconnect the session.");
    }

    #[test]
    fn catalog_filter_drops_disabled_names_only() {
        let off = disabled(&["aft_delete", "read"]);
        assert!(!catalog_keeps("delete", &off));
        assert!(!catalog_keeps("read", &off));
        assert!(catalog_keeps("move", &off));
        assert!(catalog_keeps("status", &off));
    }
}
