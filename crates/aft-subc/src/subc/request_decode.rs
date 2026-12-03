//! Route request body decoding and the corresponding wire refusals.

use super::*;

pub struct DecodedFrame {
    pub frame: Frame,
    pub phase_trace: PhaseTrace,
    pub parsed_body: OnceLock<Result<Value, serde_json::Error>>,
    /// The route's confinement answer from memory or an off-loop database read
    /// by `persistence::DatabaseWaits::read_confinement`. `None` until checked.
    pub confinement: Option<remote_policy::CarriedConfinement>,
    /// Saved owner candidates and policies read off-loop for code-mode admission.
    pub codemode_policies: Option<codemode_owners::CallRead>,
    /// Result of restoring launch grants for this frame; retain it so later
    /// admission waits do not repeat restoration.
    pub launch_restore: Option<Result<(), subc_protocol::ErrorBody>>,
}

impl DecodedFrame {
    /// Whether the call ledger admitted this call before it went to wait for a
    /// codemode owner, policy or confinement read.
    pub(super) fn recorded(&self) -> bool {
        self.codemode_policies
            .as_ref()
            .is_some_and(|read| read.recorded)
    }

    pub(super) fn body(&self) -> Result<&Value, &serde_json::Error> {
        self.parsed_body
            .get_or_init(|| serde_json::from_slice(&self.frame.body))
            .as_ref()
    }
}

// Keep the management fallback only when typed legacy decoding fails. Ordinary
// tool calls move their already-parsed arguments into the request without a clone.
pub fn decode_legacy_route_request(envelope: Value) -> Result<RouteRequest, SubcError> {
    let management = envelope.get("op").and_then(Value::as_str).map(|op| {
        (
            op.to_owned(),
            envelope.get("params").cloned().unwrap_or_else(|| json!({})),
        )
    });
    match serde_json::from_value::<RouteRequest>(envelope) {
        Ok(request) => Ok(request),
        Err(error) => {
            let Some((name, arguments)) = management else {
                return Err(SubcError::Json(error));
            };
            Ok(RouteRequest::ToolCall(ToolCallRequest {
                name,
                handles_progress: false,
                arguments,
                edit_slot_survives: None,
                preview: false,
                worker_session: false,
                host_tool_names: None,
                preset: None,
                v1_role: None,
                call_key: None,
                schema_pin: None,
                ignored_arguments: Vec::new(),
            }))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum RouteRequest {
    BgEvents(BgEventsRequest),
    ToolCall(ToolCallRequest),
}

#[derive(Debug, Deserialize)]
pub struct BgEventsRequest {
    pub(super) op: BgEventsOp,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BgEventsOp {
    BgEvents,
}

/// A tool call as AFT decodes it from a route `REQUEST` body.
///
/// This is AFT's own type rather than `subc_protocol::tool_call::ToolCallRequest`
/// because the AFT plugins also send `edit_slot_survives` and `preview`, which
/// the shared type has no fields for; decoding into it would silently drop
/// both. The members the two share (`name`, `arguments`, `call_key`,
/// `schema_pin`) keep the shared type's wire names.
#[derive(Debug, Deserialize)]
pub struct ToolCallRequest {
    /// The transport has a receiver for request-scoped progress pushes.
    #[serde(default)]
    pub(super) handles_progress: bool,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    /// Host-computed registration fact; kept outside agent-controlled arguments.
    #[serde(default)]
    pub edit_slot_survives: Option<bool>,
    /// Server-owned preview control (B1c-0): the plugin's mutation flow is
    /// preview -> permission ask -> apply. Dropping this field made "preview"
    /// calls mutate disk before the permission prompt and the subsequent
    /// apply fail with not-found.
    #[serde(default)]
    pub preview: bool,
    /// The caller is a delegated worker session. The AFT plugins set it next
    /// to the call, like `preview`, and never inside the agent's `arguments`;
    /// see `RawRequest::worker_session`. Read it through
    /// [`ToolCallRequest::caller_role`].
    #[serde(default)]
    pub worker_session: bool,
    /// The caller's names for AFT's command and patch tools (see
    /// `RawRequest::host_tool_names`). The OpenCode 2 plugin sets it next to
    /// the call on every request, like `worker_session`; a route serving
    /// several hosts' sessions on one root therefore words each reply for its
    /// own caller. Absent leaves the default names.
    #[serde(default)]
    pub(super) host_tool_names: Option<Value>,
    /// The catalog preset the call names (subc-protocol 0.29's
    /// `ToolCallRequest.preset`, set by the consumer beside `call_key`). It
    /// decides the call's role; see `tool_provider::resolve_caller_role`.
    #[serde(default)]
    pub(super) preset: Option<String>,
    /// The role a v1 call resolved at admission, from the catalog preset it
    /// names (`tool_provider::caller_role`). Never decoded from the wire: a v1
    /// body has no `worker_session`, and a legacy body leaves this `None`.
    #[serde(skip)]
    pub(super) v1_role: Option<tool_provider::CallerRole>,
    /// The consumer's own key for this call, which lets it recognise the
    /// same call arriving twice. Checked with subc-protocol's validator
    /// before anything runs; a bash call records it on its background task.
    /// `None` means this consumer sends no key (the OpenCode and Pi plugins),
    /// in which case the task id AFT mints stands in for it.
    #[serde(default)]
    pub call_key: Option<String>,
    /// The catalog version the consumer built this call against. Checked with
    /// the same shape validator as `call_key` and otherwise not acted on yet:
    /// refusing a call whose pin no longer matches the catalog comes later.
    #[serde(default)]
    pub schema_pin: Option<String>,
    /// Arguments that admission took out of a v1 call because the tool doesn't
    /// have them. Never decoded from the wire.
    #[serde(skip)]
    pub(super) ignored_arguments: Vec<String>,
}

impl ToolCallRequest {
    /// The role this call runs under: the v1 role resolved at admission, or
    /// on a legacy route the role its preset (or, without one, the plugins'
    /// `worker_session` flag) resolves to. Every worker-specific behaviour
    /// downstream reads the resolved role's `is_worker()`.
    pub(super) fn caller_role(
        &self,
        route_scope: Option<subc_protocol::scope::ScopeKind>,
    ) -> Result<tool_provider::CallerRole, subc_protocol::ErrorBody> {
        match self.v1_role {
            Some(role) => Ok(role),
            None => tool_provider::resolve_caller_role(
                self.preset.as_deref(),
                route_scope,
                self.worker_session,
            ),
        }
    }
}

/// Counts a scoped route's first tool call in the health metrics. A call on
/// any route, refused or not, marks the route; only the first one counts.
pub(super) fn note_route_tool_call(identity: &RouteIdentity, metrics: &DispatchPathMetrics) {
    if identity.scope.is_some() && !identity.made_tool_call.swap(true, Ordering::Relaxed) {
        metrics.record_scoped_route_with_tool_calls();
    }
}

/// Answers a route request whose body does not decode with `invalid_request`
/// for that one request. Like [`refuse_undecodable_control_request`], a body
/// AFT cannot read must never end the frame loop and every route with it.
pub(super) async fn refuse_undecodable_route_request(
    tx: &WriterSender,
    frame: &Frame,
    error: &serde_json::Error,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let reason = brief_decode_error(error);
    log::warn!(
        "subc attach: refusing route request channel={} corr={} whose body does not decode ({} bytes): {reason}",
        frame.header.channel,
        frame.header.corr,
        frame.body.len()
    );
    let refusal = build_error_frame_with_detail(
        frame.header.ver,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        frame.header.flags,
        "invalid_request",
        &format!("request body does not decode: {reason}"),
        json!({ "field": "body" }),
    )?;
    send_reliable_writer_frame(tx, metrics, refusal, "undecodable route request error").await
}

/// Check the consumer-chosen opaque tokens on a call (`call_key`,
/// `schema_pin`) with subc-protocol's shared validator, before anything runs.
pub(super) fn validate_opaque_call_fields(
    call: &ToolCallRequest,
) -> Result<(), subc_protocol::tool_call::OpaqueFieldError> {
    if let Some(key) = call.call_key.as_deref() {
        subc_protocol::tool_call::validate_call_key(key)?;
    }
    if let Some(pin) = call.schema_pin.as_deref() {
        subc_protocol::tool_call::validate_schema_pin(pin)?;
    }
    Ok(())
}

/// The error frame for a tool call whose `call_key` or `schema_pin` fails
/// subc-protocol's shape check: `invalid_request`, with the refused field
/// named in `detail` so the consumer can tell which of its own tokens, not
/// the tool arguments, was at fault.
pub(super) fn opaque_field_refusal_frame(
    frame: &Frame,
    error: &subc_protocol::tool_call::OpaqueFieldError,
) -> Result<Frame, SubcError> {
    build_error_frame_with_detail(
        frame.header.ver,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        frame.header.flags,
        "invalid_request",
        &error.to_string(),
        json!({ "field": error.field() }),
    )
}
