use serde::{Deserialize, Serialize};

pub mod catalog_presence;
pub mod module_list;

pub const RESULT_FORMAT: &str = "tool-result/v1";
/// Optional tool-result metadata used only for drawing a harness tool card.
pub const HARNESS_DISPLAY_META_KEY: &str = "cortexkit/harness-display";

/// Remove the optional card without touching other metadata or result fields.
pub fn remove_harness_display(result: &mut serde_json::Value) -> bool {
    let Some(result) = result.as_object_mut() else {
        return false;
    };
    let Some(meta) = result
        .get_mut("_meta")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    if meta.remove(HARNESS_DISPLAY_META_KEY).is_none() {
        return false;
    }
    if meta.is_empty() {
        result.remove("_meta");
    }
    true
}

use crate::list_envelope::ListEnvelope;

/// Keep existing request-error handling when SUBC reports a dead route separately.
/// A dead route does not establish that the call was never delivered.
pub fn preserve_module_call_error(error: subc_client_rs::CallError) -> subc_client_rs::CallError {
    match error {
        subc_client_rs::CallError::RouteDead(body) => subc_client_rs::CallError::Module(*body),
        other => other,
    }
}

/// Full payload returned by the `status` command and cached by status push frames.
pub type StatusPayload = serde_json::Value;

/// v0.18 streaming semantics for hoisted bash.
///
/// Foreground `bash` execution may emit zero or more `progress` frames before
/// its final `Response`. Each progress frame is NDJSON on stdout with the same
/// `request_id` as the original request and a `kind` of `stdout` or `stderr`.
/// The final response remains the existing `{ id, success, ... }` envelope so
/// older callers can ignore streaming frames. Bash permission prompts surface
/// through the `permission_required` error code, which carries the permission
/// ask payload the plugin uses to prompt and retry.
pub const ERROR_PERMISSION_REQUIRED: &str = "permission_required";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgressFrame {
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub request_id: String,
    pub kind: ProgressKind,
    pub chunk: String,
    /// Transport-only destination, captured by the request's dispatch scope.
    /// It is never part of the JSON body consumed by bridges.
    #[serde(skip)]
    pub origin: Option<ProgressOrigin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProgressOrigin {
    pub channel: u16,
    pub epoch: u32,
    pub corr: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PermissionAskFrame {
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub request_id: String,
    pub asks: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct BashCompletedFrame {
    /// In-process link back to the registry's pending completion.
    #[serde(skip)]
    pub ingress_missed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[serde(skip)]
    pub launching_identity: Option<TaskIdentity>,
    #[serde(
        rename = "_bash_changed_files",
        skip_serializing_if = "Option::is_none"
    )]
    pub changed_files: Option<Report>,
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub task_id: String,
    pub session_id: String,
    pub status: BgTaskStatus,
    pub exit_code: Option<i64>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_command: Option<String>,
    /// Tail of stdout+stderr (≤300 bytes), already decoded as lossy UTF-8.
    /// Empty string when no output was captured. Used by plugins to inline
    /// short results in the system-reminder so agents don't need a follow-up
    /// `bash_status` round-trip for typical short commands.
    pub output_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_output_list_envelope: Option<ListEnvelope>,
    /// True when the task produced more output than `output_preview` shows
    /// (rotated buffer, file > 300 bytes, etc). Plugins use this to render a
    /// `…` prefix and signal that `bash_status` would return more.
    pub output_truncated: bool,
    /// Token count of raw stdout+stderr before compression. Omitted when the
    /// payload exceeded the 128 KiB per-stream tokenization cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_tokens: Option<u32>,
    /// Token count of the compressed completion payload. Omitted when raw
    /// tokenization was skipped due to the cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compressed_tokens: Option<u32>,
    /// True when output exceeded the tokenization cap and was not measured.
    pub tokens_skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    /// The build server's memory-kill cause and measurements, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_oom_kill: Option<RemoteOomKill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_result_warning: Option<String>,
    /// True when capture was incomplete; status still reflects the child exit.
    #[serde(skip_serializing_if = "is_false")]
    pub output_incomplete: bool,
    pub live_descendants: Option<Vec<LiveDescendant>>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub live_descendants_omitted: usize,
    /// For a finished task, why `live_descendants` is null, or, with
    /// `listing_incomplete`, why the list may be only part of the group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_descendants_unavailable: Option<LiveDescendantsUnavailable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_descendants_summary: Option<String>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
pub struct BashLongRunningFrame {
    #[serde(skip)]
    pub launching_identity: Option<TaskIdentity>,
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub task_id: String,
    pub session_id: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_command: Option<String>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_timing: Option<BashRemoteTiming>,
    #[serde(skip_serializing_if = "is_false")]
    pub waiting_for_server: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum BashRemoteTiming {
    Queued {
        #[serde(skip_serializing_if = "Option::is_none")]
        position: Option<u32>,
    },
    Running {
        queued_ms: u64,
        running_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct BashPatternMatchFrame {
    /// The originating registry already saved the pending match for a later drain.
    #[serde(skip)]
    pub durable_pending: bool,
    #[serde(skip)]
    pub launching_identity: Option<TaskIdentity>,
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub task_id: String,
    pub session_id: String,
    pub watch_id: String,
    pub match_text: String,
    pub match_offset: u64,
    pub context: String,
    pub once: bool,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<crate::task_watch_lines::LineBatch>,
}

/// Pushed after configure has completed, when the deferred file walk and
/// language detection produce warnings (missing formatter/checker/LSP binaries,
/// and search-index file-count warnings). The walk runs in a background
/// thread so configure itself returns in <100 ms even on huge directories
/// (e.g. user's $HOME). When the walk finishes, AFT pushes one frame with
/// the merged warnings — the plugin delivers them through the same path as
/// the synchronous warnings that configure used to return.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigureWarningsFrame {
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    /// Session id from the configure request that spawned the deferred walk.
    /// Project-shared bridges can serve multiple sessions, so plugins need this
    /// to route async warning notifications back to the initiating session.
    pub session_id: Option<String>,
    /// Project root the warnings refer to. Plugins use this to scope the
    /// session-id deduplication of repeated identical warnings.
    pub project_root: String,
    /// Merged formatter/checker/LSP missing-binary warnings.
    pub warnings: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusChangedFrame {
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub session_id: Option<String>,
    pub snapshot: StatusPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum PushFrame {
    Progress(ProgressFrame),
    BashCompleted(BashCompletedFrame),
    BashLongRunning(BashLongRunningFrame),
    BashPatternMatch(BashPatternMatchFrame),
    ConfigureWarnings(ConfigureWarningsFrame),
    StatusChanged(StatusChangedFrame),
}

impl PermissionAskFrame {
    pub fn new(request_id: impl Into<String>, asks: serde_json::Value) -> Self {
        Self {
            frame_type: "permission_ask",
            request_id: request_id.into(),
            asks,
        }
    }
}

impl ProgressFrame {
    pub fn new(
        request_id: impl Into<String>,
        kind: ProgressKind,
        chunk: impl Into<String>,
    ) -> Self {
        Self {
            frame_type: "progress",
            request_id: request_id.into(),
            kind,
            chunk: chunk.into(),
            origin: None,
        }
    }
}

impl ConfigureWarningsFrame {
    pub fn new(project_root: impl Into<String>, warnings: Vec<serde_json::Value>) -> Self {
        Self::new_with_session_id(None, project_root, warnings)
    }

    pub fn new_with_session_id(
        session_id: Option<String>,
        project_root: impl Into<String>,
        warnings: Vec<serde_json::Value>,
    ) -> Self {
        Self {
            frame_type: "configure_warnings",
            session_id,
            project_root: project_root.into(),
            warnings,
        }
    }
}

impl StatusChangedFrame {
    pub fn new(session_id: Option<String>, snapshot: StatusPayload) -> Self {
        Self {
            frame_type: "status_changed",
            session_id,
            snapshot: status_push_payload(snapshot),
        }
    }
}

fn status_push_payload(mut snapshot: StatusPayload) -> StatusPayload {
    if let Some(object) = snapshot.as_object_mut() {
        object.remove("session");
        if let Some(compression) = object
            .get_mut("compression")
            .and_then(serde_json::Value::as_object_mut)
        {
            compression.remove("session");
        }
    }
    snapshot
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_identity_and_remote_oom_fields_keep_their_wire_shape() {
        let identity = super::TaskIdentity {
            principal: None,
            harness: "opencode".into(),
            session: "session".into(),
        };
        let value =
            serde_json::json!({"principal": null, "harness": "opencode", "session": "session"});
        assert_eq!(serde_json::to_value(&identity).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<super::TaskIdentity>(value).unwrap(),
            identity
        );
        let oom = super::RemoteOomKill {
            cause: "job_limit".into(),
            memory_stated_mib: None,
            memory_peak_working_mib: Some(17),
        };
        assert_eq!(
            serde_json::to_value(oom).unwrap(),
            serde_json::json!({"cause":"job_limit", "memory_peak_working_mib":17})
        );
    }

    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize)]
    struct ConfigureWarningsFrameRoundTrip {
        #[serde(rename = "type")]
        frame_type: String,
        session_id: Option<String>,
        project_root: String,
        warnings: Vec<serde_json::Value>,
    }

    #[test]
    fn configure_warnings_frame_serializes_null_session_id_by_default() {
        let frame = ConfigureWarningsFrame::new(
            "/repo",
            vec![json!({
                "kind": "formatter_not_installed",
                "tool": "biome",
                "hint": "Install biome."
            })],
        );

        let json = serde_json::to_string(&frame).expect("serialize ConfigureWarningsFrame");
        let decoded: ConfigureWarningsFrameRoundTrip =
            serde_json::from_str(&json).expect("deserialize ConfigureWarningsFrame JSON");

        assert_eq!(decoded.session_id, None);
    }

    #[test]
    fn configure_warnings_frame_serializes_session_id() {
        let frame = ConfigureWarningsFrame::new_with_session_id(
            Some("session-1".to_string()),
            "/repo",
            vec![json!({
                "kind": "formatter_not_installed",
                "tool": "biome",
                "hint": "Install biome."
            })],
        );

        let json = serde_json::to_string(&frame).expect("serialize ConfigureWarningsFrame");
        let decoded: ConfigureWarningsFrameRoundTrip =
            serde_json::from_str(&json).expect("deserialize ConfigureWarningsFrame JSON");

        assert_eq!(decoded.frame_type, "configure_warnings");
        assert_eq!(decoded.session_id.as_deref(), Some("session-1"));
        assert_eq!(decoded.project_root, "/repo");
        assert_eq!(decoded.warnings[0]["tool"], "biome");
    }

    #[test]
    fn status_changed_frame_serializes_correctly() {
        let frame = StatusChangedFrame::new(
            None,
            json!({
                "version": "0.24.0",
                "project_root": "/repo",
                "cache_role": "main",
                "canonical_root": "/repo",
                "search_index": { "status": "ready" },
                "semantic_index": { "status": "disabled" },
            }),
        );

        let json = serde_json::to_value(PushFrame::StatusChanged(frame)).unwrap();
        assert_eq!(json["type"], "status_changed");
        assert!(json["session_id"].is_null());
        assert_eq!(json["snapshot"]["cache_role"], "main");
        assert_eq!(json["snapshot"]["project_root"], "/repo");
    }

    #[test]
    fn status_changed_frame_strips_session_scoped_push_fields() {
        let frame = StatusChangedFrame::new(
            None,
            json!({
                "version": "0.24.0",
                "checkpoints_total": 7,
                "session": { "id": "default", "tracked_files": 2, "checkpoints": 1 },
                "compression": {
                    "project": { "events": 3 },
                    "session": { "events": 99 }
                }
            }),
        );

        assert!(frame.snapshot.get("session").is_none());
        assert_eq!(frame.snapshot["checkpoints_total"], 7);
        assert_eq!(frame.snapshot["compression"]["project"]["events"], 3);
        assert!(frame.snapshot["compression"].get("session").is_none());
    }
}

impl BashCompletedFrame {
    pub fn new(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        status: BgTaskStatus,
        exit_code: Option<i64>,
        command: impl Into<String>,
        output_preview: impl Into<String>,
        output_truncated: bool,
        original_tokens: Option<u32>,
        compressed_tokens: Option<u32>,
        tokens_skipped: bool,
    ) -> Self {
        Self {
            frame_type: "bash_completed",
            ingress_missed: None,
            launching_identity: None,
            changed_files: None,
            task_id: task_id.into(),
            session_id: session_id.into(),
            status,
            exit_code,
            command: command.into(),
            display_command: None,
            output_preview: output_preview.into(),
            bash_output_list_envelope: None,
            output_truncated,
            original_tokens,
            compressed_tokens,
            tokens_skipped,
            status_reason: None,
            remote_oom_kill: None,
            remote_result_warning: None,
            output_incomplete: false,
            live_descendants: None,
            live_descendants_omitted: 0,
            live_descendants_unavailable: None,
            live_descendants_summary: None,
        }
    }
}

impl BashLongRunningFrame {
    pub fn new(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        command: impl Into<String>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            frame_type: "bash_long_running",
            launching_identity: None,
            task_id: task_id.into(),
            session_id: session_id.into(),
            command: command.into(),
            elapsed_ms,
            display_command: None,
            remote_timing: None,
            waiting_for_server: false,
        }
    }
}

impl BashPatternMatchFrame {
    pub fn new(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        watch_id: impl Into<String>,
        match_text: impl Into<String>,
        match_offset: u64,
        context: impl Into<String>,
        once: bool,
    ) -> Self {
        Self {
            frame_type: "bash_pattern_match",
            durable_pending: false,
            launching_identity: None,
            batch: None,
            task_id: task_id.into(),
            session_id: session_id.into(),
            watch_id: watch_id.into(),
            match_text: match_text.into(),
            match_offset,
            context: context.into(),
            once,
            reason: "pattern_match",
            display_command: None,
        }
    }

    pub fn task_exit(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        match_text: impl Into<String>,
        context: impl Into<String>,
    ) -> Self {
        Self {
            frame_type: "bash_pattern_match",
            durable_pending: false,
            launching_identity: None,
            batch: None,
            task_id: task_id.into(),
            session_id: session_id.into(),
            watch_id: "exit".to_string(),
            match_text: match_text.into(),
            match_offset: 0,
            context: context.into(),
            once: true,
            reason: "task_exit",
            display_command: None,
        }
    }

    pub fn watch_target_erased(
        task_id: impl Into<String>,
        session_id: impl Into<String>,
        watch_id: impl Into<String>,
        match_text: impl Into<String>,
        context: impl Into<String>,
    ) -> Self {
        // Erasure ends the watch just like task exit. Keep the existing terminal
        // reason because clients only accept pattern_match and task_exit.
        Self {
            frame_type: "bash_pattern_match",
            durable_pending: false,
            launching_identity: None,
            batch: None,
            task_id: task_id.into(),
            session_id: session_id.into(),
            watch_id: watch_id.into(),
            match_text: match_text.into(),
            match_offset: 0,
            context: context.into(),
            once: true,
            reason: "task_exit",
            display_command: None,
        }
    }
}

/// Fallback session identifier used when a request arrives without one.
///
/// Introduced alongside project-shared bridges (issue #14): one `aft` process
/// can now serve many OpenCode sessions in the same project. Undo/checkpoint
/// state is partitioned by session inside Rust, but callers that haven't been
/// updated to pass `session_id` (older plugins, direct CLI usage, tests) still
/// need to work — they share this default namespace.
///
/// Also used as the migration target for legacy pre-session backups on disk.
pub const DEFAULT_SESSION_ID: &str = "__default__";

/// Inbound request envelope.
///
/// Two-stage parse: deserialize this first to get `id` + `command`, then
/// dispatch on `command` and pull specific params from the flattened `params`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawRequest {
    /// Unique while pending on one standalone connection, across all sessions.
    /// Reusing an ID is allowed after the earlier response has completed.
    pub id: String,
    #[serde(alias = "method")]
    pub command: String,
    /// Optional LSP hints from the plugin (R031 forward compatibility).
    #[serde(default)]
    pub lsp_hints: Option<serde_json::Value>,
    /// Optional session namespace for undo/checkpoint isolation.
    ///
    /// When the plugin passes `session_id`, Rust partitions backup/checkpoint
    /// state by it so concurrent OpenCode sessions sharing one bridge can't
    /// see or restore each other's snapshots. When absent, falls back to
    /// [`DEFAULT_SESSION_ID`].
    #[serde(default)]
    pub session_id: Option<String>,
    /// All remaining fields are captured here for per-command deserialization.
    #[serde(flatten)]
    pub params: serde_json::Value,
}

impl RawRequest {
    /// Session namespace for this request, falling back to [`DEFAULT_SESSION_ID`]
    /// when the plugin didn't supply one.
    pub fn session(&self) -> &str {
        self.session_id.as_deref().unwrap_or(DEFAULT_SESSION_ID)
    }

    /// Whether the caller is a delegated worker (subagent) session rather than
    /// a primary one.
    ///
    /// The plugins attach `worker_session: true` to every request from a
    /// worker, next to `session_id`; it is absent (false) for a primary
    /// session and for any caller that predates it. A worker cannot be woken
    /// once its turn ends, so the text it is shown must never promise a later
    /// reminder or tell it to end its turn. The field normally sits at the top
    /// level; it is also read from a nested `params` object, the shape some
    /// in-process requests are built in.
    pub fn worker_session(&self) -> bool {
        let flag = |value: &serde_json::Value| {
            value
                .get(WORKER_SESSION_FIELD)
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        };
        flag(&self.params) || self.params.get("params").is_some_and(flag)
    }

    /// The names the caller's host registered AFT's command and patch tools
    /// under (see [`crate::host_tool_names`]), for reply text that tells the
    /// agent which tool to call. Read from the `host_tool_names` envelope field,
    /// at the top level or in a nested `params` object like
    /// [`RawRequest::worker_session`]. Absent, or not a valid map, gives the
    /// default names: the field only changes how text is worded, so a bad value
    /// is logged and never fails the request.
    pub fn host_tool_names(&self) -> crate::host_tool_names::HostToolNames {
        self.sent_host_tool_names().unwrap_or_default()
    }

    /// The names from the `host_tool_names` envelope field, or `None` when the
    /// request has no usable field. Lets a caller forward the names onward
    /// only when the request carried them.
    pub fn sent_host_tool_names(&self) -> Option<crate::host_tool_names::HostToolNames> {
        use crate::host_tool_names::{HostToolNames, HOST_TOOL_NAMES_FIELD};
        let field = self.params.get(HOST_TOOL_NAMES_FIELD).or_else(|| {
            self.params
                .get("params")
                .and_then(|nested| nested.get(HOST_TOOL_NAMES_FIELD))
        })?;
        HostToolNames::from_request_field(Some(field))
            .map_err(|error| {
                log::warn!("request {}: {error}; using the default tool names", self.id);
            })
            .ok()
    }
}

/// Request field that marks the caller as a delegated worker session; see
/// [`RawRequest::worker_session`].
pub const WORKER_SESSION_FIELD: &str = "worker_session";

/// Outbound response envelope.
///
/// `data` is flattened into the top-level JSON object, so a response like
/// `Response { id: "1", success: true, data: json!({"command": "pong"}) }`
/// serializes to `{"id":"1","success":true,"command":"pong"}`.
///
/// # Honest reporting convention (tri-state)
///
/// Tools that search, check, or otherwise produce results MUST follow this
/// convention so agents can distinguish "did the work, found nothing" from
/// "couldn't do the work" from "partially did the work":
///
/// 1. **`success: false`** — the requested work could not be performed.
///    Includes a `code` (e.g., `"path_not_found"`, `"no_lsp_server"`,
///    `"project_too_large"`) and a human-readable `message`. The agent
///    should treat this as an error and read the message.
///
/// 2. **`success: true` + completion signaling** — the work was performed.
///    Tools must report whether the result is *complete* OR which subset
///    was actually performed. Conventional fields:
///    - `complete: true` — full result, agent can trust absence of items
///    - `complete: false` + `pending_files: [...]` / `unchecked_files: [...]`
///      / `scope_warnings: [...]` — partial result, with named gaps
///    - `removed: true|false` (for mutations) — did the file actually change
///    - `skipped_files: [{file, reason}]` — files we couldn't process inside
///      the requested scope
///    - `no_files_matched_scope: bool` — the scope (path/glob) found zero
///      candidates (distinct from "candidates found, no matches")
///
/// 3. **Side-effect skip codes** — when the main work succeeded but a
///    non-essential side step was skipped (e.g., post-write formatting),
///    use a `<step>_skipped_reason` field. Approved values:
///    - `format_skipped_reason`: `"unsupported_language"` |
///      `"no_formatter_configured"` | `"formatter_not_installed"` |
///      `"formatter_excluded_path"` | `"file_changed"` | `"file_deleted"` |
///      `"timeout"` | `"error"`
///    - `validate_skipped_reason`: `"unsupported_language"` |
///      `"no_checker_configured"` | `"checker_not_installed"` |
///      `"timeout"` | `"error"`
///
/// **Anti-patterns to avoid:**
/// - Returning `success: true` with empty results when the scope didn't
///   resolve to any files — agent reads as "all clear" but really nothing
///   was checked. Use `no_files_matched_scope: true` or
///   `success: false, code: "path_not_found"`.
/// - Reusing `format_skipped_reason: "not_found"` for two different causes
///   ("no formatter configured" vs "configured formatter binary missing").
///   The agent can't act on the ambiguous code.
///
/// See ARCHITECTURE.md "Honest reporting convention" for the full rationale.
#[derive(Debug, Serialize)]
pub struct Response {
    pub id: String,
    pub success: bool,
    #[serde(flatten)]
    pub data: serde_json::Value,
    /// Delivery decisions are internal and never appear in a tool response.
    #[serde(skip)]
    pub notices: crate::pending_notices::PendingNotices,
}

/// Parameters for the `echo` command.
#[derive(Debug, Deserialize)]
pub struct EchoParams {
    pub message: String,
}

impl Response {
    /// Build a success response with arbitrary data merged at the top level.
    pub fn success(id: impl Into<String>, data: serde_json::Value) -> Self {
        Response {
            id: id.into(),
            success: true,
            data,
            notices: Default::default(),
        }
    }

    /// Build an error response with `code` and `message` fields.
    pub fn error(id: impl Into<String>, code: &str, message: impl Into<String>) -> Self {
        Response {
            id: id.into(),
            success: false,
            data: serde_json::json!({
                "code": code,
                "message": message.into(),
            }),
            notices: Default::default(),
        }
    }

    pub fn from_error(id: impl Into<String>, error: &crate::error::AftError) -> Self {
        Self {
            id: id.into(),
            success: false,
            data: error.to_error_json(),
            notices: Default::default(),
        }
    }

    /// Build an error response with `code`, `message`, and additional structured data.
    ///
    /// The `extra` fields are merged into the top-level response alongside `code` and `message`.
    pub fn error_with_data(
        id: impl Into<String>,
        code: &str,
        message: impl Into<String>,
        extra: serde_json::Value,
    ) -> Self {
        let mut data = serde_json::json!({
            "code": code,
            "message": message.into(),
        });
        if let (Some(base), serde_json::Value::Object(ext)) = (data.as_object_mut(), extra) {
            base.extend(ext);
        }
        Response {
            id: id.into(),
            success: false,
            data,
            notices: Default::default(),
        }
    }
}
#[test]
fn error_response_preserves_owned_extra_fields() {
    let extra = serde_json::json!({"nested":{"values":[1,2]}, "detail":"owned"});
    let detail_allocation = extra["detail"].as_str().unwrap().as_ptr();
    let response = Response::error_with_data("extra", "failure", "message", extra);
    assert_eq!(
        response.data["detail"].as_str().unwrap().as_ptr(),
        detail_allocation,
        "owned error extras must move without cloning their strings"
    );
    let value = serde_json::to_value(response).unwrap();
    assert_eq!(value["nested"]["values"], serde_json::json!([1, 2]));
    assert_eq!(value["detail"], "owned");
    assert_eq!(value["code"], "failure");
    assert_eq!(value["message"], "message");
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BgTaskStatus {
    Starting,
    Running,
    Killing,
    Completed,
    Failed,
    Killed,
    TimedOut,
    FateUnknown,
}

impl BgTaskStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            BgTaskStatus::Completed
                | BgTaskStatus::Failed
                | BgTaskStatus::Killed
                | BgTaskStatus::TimedOut
                | BgTaskStatus::FateUnknown
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_lines_list_envelope: Option<ListEnvelope>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub text: String,
    pub files: Vec<ChangedFile>,
    pub incomplete: Vec<String>,
    pub changed_files_list_envelope: ListEnvelope,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveDescendant {
    pub pid: u32,
    pub comm: String,
    /// The first word of the process's first argument (normally the program
    /// path it was started as), or its command name when that argument cannot
    /// be read. Never any later argument.
    pub argv0: String,
    /// Name of the user that owns the process (its real user ID), or the
    /// numeric ID when the account has no name. Absent when it could not be
    /// read, and on records written before AFT recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The process's executable name, followed by `…` when it was started
    /// with arguments. The arguments themselves are never kept: they can hold
    /// a credential (`--token "$DEPLOY_TOKEN"`, a value read from a file) that
    /// no pattern can recognise, and this field reaches the task record, the
    /// status reply and the completion notice. Absent on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Why a task has no list of surviving process-group members. A list, even an
/// empty one, always means AFT checked; this says why it could not.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LiveDescendantsUnavailable {
    /// This platform has no process-group listing AFT can use (Windows, and
    /// Unix systems other than Linux and macOS).
    UnsupportedPlatform,
    /// The task has no recorded process group.
    NoProcessGroup,
    /// Listing the group's members failed, for example because `/proc`
    /// could not be read.
    ListingFailed,
    /// The listing could not account for every process that may belong to the
    /// group: some were hidden or unreadable, for example because `/proc` is
    /// mounted with `hidepid`. Any members it did identify are still listed;
    /// others may also be running.
    ListingIncomplete,
    /// AFT did not check this task's group: a remote job, a pseudoterminal
    /// task that ended on its own, or a record written by an older AFT.
    NotChecked,
}

impl LiveDescendantsUnavailable {
    /// The reason to record when a task has no process group to list.
    pub fn without_group() -> Self {
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            Self::NoProcessGroup
        } else {
            Self::UnsupportedPlatform
        }
    }
}

/// A consumer's session namespace, attested by the transport rather than tool arguments.
/// Route channels and epochs are deliberately excluded so reconnects retain ownership.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskIdentity {
    pub principal: Option<String>,
    #[serde(deserialize_with = "deserialize_task_harness")]
    pub harness: String,
    pub session: String,
}

fn deserialize_task_harness<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let raw = String::deserialize(deserializer)?;
    Ok(raw
        .parse::<crate::harness::Harness>()
        .map(|harness| harness.wire_label())
        .unwrap_or(raw))
}

/// Memory-kill facts reported by the build server, not the local memory cap.
#[derive(Clone, Debug, Serialize)]
pub struct RemoteOomKill {
    pub cause: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_stated_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_working_mib: Option<u64>,
}
