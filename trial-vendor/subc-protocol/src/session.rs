//! Session route control wire contract.
//!
//! subc has two distinct channel-0 handshakes. Module registration is the
//! module-to-subc `HELLO`/`HELLO_ACK` handshake that registers the manifest and
//! liveness. Route bind is the client-to-subc-to-module request/response
//! handshake that binds one client route to a module route channel.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use cortexkit_causes::Causes;
use subc_config::Digest;

use crate::{
    call_mode::CallMode,
    manifest::{CapabilityDeclarations, ProviderRole},
    operator_review::OperatorReview,
    scope::{
        ScopeEnd, ScopeEndResult, ScopeEnded, ScopeRecord, ScopeRecordResult, ScopeStamp,
        ScopeStatus,
    },
    BindIdentity, Principal, RouteCloseReason, RouteTarget,
};

pub use crate::operator_review::OPERATOR_CONFIRM_REVIEW_CAPABILITY;

pub const MODULE_CONTROL_OP_HEALTH_CHECK: &str = "health.check";
pub const MODULE_TO_SUBC_OP_CATALOG_UPDATE: &str = "catalog.update";
pub const MODULE_TO_SUBC_OP_CATALOG_UPDATE_ROLE_DECLARATIONS: &str =
    "catalog.update_role_declarations";
pub const APP_LAUNCH_SUSPENDED_OP: &str = "app.launch_suspended";
pub const APP_LAUNCH_SETTLED_OP: &str = "app.launch_settled";
/// HELLO_ACK capability: this service understands
/// [`OperatorConfirmRequest::answer_at`] and says in the reply where and how
/// the question was answered. Check it on the current connection before you
/// send the member. A service without it may ignore the member and ask
/// everywhere.
pub const OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY: &str = "operator-confirm-answer-at/v1";
/// HELLO_ACK capability for display-only facts beside an operator confirmation summary.
pub const OPERATOR_CONFIRM_WORDS_CAPABILITY: &str = "operator-confirm-words/v1";
/// HELLO_ACK capability for daemon-mediated suspended app launches.
pub const APP_LAUNCH_SUSPENDED_CAPABILITY: &str = "app-launch-suspended/v1";

/// Catalog capability advertised by the module that handles phone presence requests.
pub const PRESENCE_REQUEST_CAPABILITY: &str = "presence-request/v1";
/// Catalog capability for asking for presence on any paired device.
pub const ANY_DEVICE_PRESENCE_CAPABILITY: &str = "presence-request-any/v1";
/// Catalog capability required in addition to the applicable presence capability for a review.
pub const PRESENCE_REQUEST_REVIEW_CAPABILITY: &str = "presence-request-review/v1";
/// Capability for a relay that can forward optional confirmation facts.
pub const PRESENCE_REQUEST_WORDS_CAPABILITY: &str = "presence-request-words/v1";
/// Catalog capability for receiving the service's verdict on a presence answer.
pub const PRESENCE_RESULT_CAPABILITY: &str = "presence-result/v1";
/// Maximum size in bytes of the JSON value of `presence.request.words`.
pub const MAX_PRESENCE_WORDS_BYTES: usize = 4096;
/// Daemon-to-module channel-0 operation for checking presence on paired devices.
pub const PRESENCE_REQUEST_OP: &str = "presence.request";
/// Reply operation for a review-bearing presence request.
pub const PRESENCE_REVIEW_ANSWER_OP: &str = "presence.review_answer";
/// Daemon-to-module channel-0 push reporting whether a presence answer counted.
pub const PRESENCE_RESULT_OP: &str = "presence.result";
pub const OPERATOR_REVIEW_READY_OP: &str = "operator.review_ready";

/// Tells the service who changed a settings file. Only `reserved:aft` may send it.
pub const CONFIG_EDIT_NOTE_OP: &str = "config.edit_note";

/// One change of a settings file and who made it. The service puts the names
/// beside a plan for the file; they are for display and approve nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ConfigEditNote {
    op: ConfigEditNoteOp,
    /// The absolute path, spelled as in `view.settings_file_change.files`.
    pub path: String,
    /// The SHA-256 of the file's bytes before the change, or `None` where there
    /// was no file. The member must be there, also when it is `null`: a note
    /// without it says nothing about where the change started.
    #[serde(deserialize_with = "present_digest")]
    pub before: Option<Digest>,
    /// The same for the bytes after the change.
    #[serde(deserialize_with = "present_digest")]
    pub after: Option<Digest>,
    pub by: ConfigEditBy,
    /// The agent's id. Absent when the session isn't one of a named agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Whether a worker of this agent made the change.
    #[serde(default)]
    pub worker: bool,
    /// The command's own description, in the agent's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ConfigEditNote {
    /// A note without a name. Set the other members before sending it.
    pub fn new(
        path: impl Into<String>,
        before: Option<Digest>,
        after: Option<Digest>,
        by: ConfigEditBy,
    ) -> Self {
        Self {
            op: ConfigEditNoteOp::Note,
            path: path.into(),
            before,
            after,
            by,
            agent_id: None,
            worker: false,
            description: None,
        }
    }
}

/// What changed the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigEditBy {
    /// A file tool did, which is exact.
    Tool,
    /// The file changed while a command ran. Nobody knows more than that.
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ConfigEditNoteOp {
    #[serde(rename = "config.edit_note")]
    Note,
}

/// `recorded` is false for a file that the service doesn't watch and for a note
/// that changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigEditNoteReply {
    op: ConfigEditNoteOp,
    pub recorded: bool,
}

impl ConfigEditNoteReply {
    pub fn new(recorded: bool) -> Self {
        Self {
            op: ConfigEditNoteOp::Note,
            recorded,
        }
    }
}

fn present_digest<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Digest>, D::Error> {
    Option::deserialize(deserializer)
}

pub const TRUST_KEYS_GET_OP: &str = "trust.keys_get";

/// Request the local key list, or ask the daemon to refresh it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustKeysGet {
    op: TrustKeysGetOp,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refresh: bool,
}

impl TrustKeysGet {
    pub fn new(refresh: bool) -> Self {
        Self {
            op: TrustKeysGetOp::Get,
            refresh,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TrustKeysGetOp {
    #[serde(rename = "trust.keys_get")]
    Get,
}

/// A consumer must independently verify the envelope before using its keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustKeysReply {
    op: TrustKeysGetOp,
    /// Exact UTF-8 bytes from the signed envelope, or null if none is usable.
    pub envelope: Option<String>,
    #[serde(flatten)]
    pub result: TrustKeysResult,
}

impl TrustKeysReply {
    pub fn new(envelope: Option<String>, result: TrustKeysResult) -> Self {
        Self {
            op: TrustKeysGetOp::Get,
            envelope,
            result,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TrustKeysResult {
    Local { source: TrustKeysSource },
    Refreshed { refresh: TrustKeysRefresh },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustKeysSource {
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustKeysRefresh {
    Advanced,
    Unchanged,
    /// Even with a usable envelope, the caller must defer new installs.
    Failed,
}

/// Ask the phone that opened the route to verify an `operator.confirm` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PresenceRequest {
    op: PresenceRequestOp,
    /// Fresh opaque ID for the exchange with the phone.
    pub request_id: String,
    /// Fingerprint of the phone that opened the route, as 32 lowercase hex digits.
    pub device: String,
    /// The module's confirmation summary, unchanged.
    pub summary: String,
    /// Optional checked phrase for the summary. The service supplies the `module` whose catalog defines it.
    #[serde(
        default,
        deserialize_with = "presence_words",
        skip_serializing_if = "Option::is_none"
    )]
    pub words: Option<Value>,
    /// The asking module's display name, or its ID if it has no display name.
    pub asked_by: String,
    /// The confirmation delivery deadline in Unix wall-clock milliseconds.
    pub expires_at_ms: u64,
    /// Unpadded base64url of the frozen canonical review, if this is a review request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
}

impl PresenceRequest {
    pub fn new(
        request_id: String,
        device: String,
        summary: String,
        asked_by: String,
        expires_at_ms: u64,
    ) -> Self {
        Self {
            op: PresenceRequestOp::Op,
            request_id,
            device,
            summary,
            words: None,
            asked_by,
            expires_at_ms,
            review: None,
            review_digest: None,
            computer_name: None,
            opened_by: None,
        }
    }

    /// Attach all review fields together, after checking the peer's catalog capabilities.
    #[must_use]
    pub fn with_review(
        mut self,
        review: String,
        review_digest: String,
        computer_name: String,
        opened_by: String,
    ) -> Self {
        self.review = Some(review);
        self.review_digest = Some(review_digest);
        self.computer_name = Some(computer_name);
        self.opened_by = Some(opened_by);
        self
    }
}

/// Ask for confirmation on any of the computer's paired devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AnyDevicePresenceRequest {
    op: PresenceRequestOp,
    #[serde(deserialize_with = "require_any_device")]
    any_device: bool,
    #[serde(default, skip_serializing, deserialize_with = "reject_device")]
    device: (),
    /// Fresh opaque ID for the exchange with the paired devices.
    pub request_id: String,
    /// Display name supplied by the daemon, not by the requesting module.
    pub computer_name: String,
    /// The module's confirmation summary, unchanged.
    pub summary: String,
    /// Optional checked phrase for the summary. The service supplies the `module` whose catalog defines it.
    #[serde(
        default,
        deserialize_with = "presence_words",
        skip_serializing_if = "Option::is_none"
    )]
    pub words: Option<Value>,
    /// The asking module's display name, or its ID if it has no display name.
    pub asked_by: String,
    /// The confirmation delivery deadline in Unix wall-clock milliseconds.
    pub expires_at_ms: u64,
    /// Unpadded base64url of the frozen canonical review, if this is a review request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_digest: Option<String>,
    /// Who opened the route, as in the canonical header; sent only with a review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
}

impl AnyDevicePresenceRequest {
    pub fn new(
        request_id: String,
        computer_name: String,
        summary: String,
        asked_by: String,
        expires_at_ms: u64,
    ) -> Self {
        Self {
            op: PresenceRequestOp::Op,
            any_device: true,
            device: (),
            request_id,
            computer_name,
            summary,
            words: None,
            asked_by,
            expires_at_ms,
            review: None,
            review_digest: None,
            opened_by: None,
        }
    }

    /// Attach the review fields together, after checking the peer's catalog capabilities.
    #[must_use]
    pub fn with_review(mut self, review: String, review_digest: String, opened_by: String) -> Self {
        self.review = Some(review);
        self.review_digest = Some(review_digest);
        self.opened_by = Some(opened_by);
        self
    }
}

fn presence_words<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(d)?;
    if raw.get().len() > MAX_PRESENCE_WORDS_BYTES {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(raw.get()) else {
        return Ok(None);
    };
    if let Ok(cortexkit_causes::Text::Phrase(phrase)) = cortexkit_causes::Text::from_json(&value) {
        if phrase.module.is_some() {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn require_any_device<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("any_device must be true"))
    }
}

fn reject_device<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "any-device presence cannot name a target device",
    ))
}

/// Answer a presence request on its original channel-0 frame correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PresenceReply {
    op: PresenceRequestOp,
    pub outcome: PresenceOutcome,
    /// An opaque explanation when the phone check was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Fingerprint of the answering device on an any-device verification or decline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// What the device signed for this yes. Only on a yes, and only to a service that lists
    /// [`TAKE_OVER_OP`](crate::approver::TAKE_OVER_OP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<crate::approver::ApprovalProof>,
}

impl PresenceReply {
    pub fn new(outcome: PresenceOutcome, reason: Option<String>) -> Self {
        Self {
            op: PresenceRequestOp::Op,
            outcome,
            reason,
            device: None,
            proof: None,
        }
    }
}

/// Result of asking the person on the phone to verify the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceOutcome {
    /// The person verified the request.
    Verified,
    /// The person declined the request.
    Declined,
    /// The phone check could not be completed.
    Unavailable,
}

/// Answer a review on the original presence request's correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PresenceReviewAnswer {
    op: PresenceReviewAnswerOp,
    pub request_id: String,
    pub review_digest: String,
    /// What the device signed for this yes. Only on a yes, and only to a service that lists
    /// [`TAKE_OVER_OP`](crate::approver::TAKE_OVER_OP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<crate::approver::ApprovalProof>,
    #[serde(flatten)]
    pub outcome: PresenceReviewOutcome,
}

impl PresenceReviewAnswer {
    pub fn new(request_id: String, review_digest: String, outcome: PresenceReviewOutcome) -> Self {
        Self {
            op: PresenceReviewAnswerOp::Op,
            request_id,
            review_digest,
            proof: None,
            outcome,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum PresenceReviewOutcome {
    Verified {
        #[serde(deserialize_with = "presence_device_fingerprint")]
        device: String,
    },
    Declined {
        #[serde(deserialize_with = "presence_device_fingerprint")]
        device: String,
    },
    Unavailable {
        reason: String,
    },
}

fn presence_device_fingerprint<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let device = String::deserialize(d)?;
    if device.len() == 32
        && device
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(device)
    } else {
        Err(serde::de::Error::custom(
            "invalid presence device fingerprint",
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PresenceReviewAnswerOp {
    #[serde(rename = "presence.review_answer")]
    Op,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PresenceRequestOp {
    #[serde(rename = "presence.request")]
    Op,
}

/// The service's verdict on one device's answer to a presence request.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct PresenceResult {
    op: PresenceResultOp,
    pub request_id: String,
    /// Fingerprint of the answering device, as 32 lowercase hex digits.
    pub device: String,
    /// A yes counted or a no was taken.
    pub counted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub causes: Option<Causes>,
}

impl PresenceResult {
    /// Pass causes only when the answer did not count.
    pub fn new(request_id: String, device: String, causes: Option<Causes>) -> Self {
        Self {
            op: PresenceResultOp::Op,
            request_id,
            device,
            counted: causes.is_none(),
            causes,
        }
    }
}

impl<'de> Deserialize<'de> for PresenceResult {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            op: PresenceResultOp,
            request_id: String,
            #[serde(deserialize_with = "presence_device_fingerprint")]
            device: String,
            counted: bool,
            #[serde(default, deserialize_with = "present")]
            causes: Option<Value>,
        }

        fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
            Value::deserialize(d).map(Some)
        }

        let wire = Wire::deserialize(decoder)?;
        let causes = match (wire.counted, wire.causes) {
            (true, None) => None,
            (false, Some(causes)) => Some(
                Causes::from_object(&serde_json::json!({"causes": causes}))
                    .ok_or_else(|| serde::de::Error::custom("uncounted presence needs causes"))?,
            ),
            _ => {
                return Err(serde::de::Error::custom(
                    "causes must appear only for uncounted presence",
                ))
            }
        };
        Ok(Self {
            op: wire.op,
            request_id: wire.request_id,
            device: wire.device,
            counted: wire.counted,
            causes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PresenceResultOp {
    #[serde(rename = "presence.result")]
    Op,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    Degraded,
    Failing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthReport {
    pub status: HealthStatus,
    /// The module's note for operators. It may hold ids, counters and JSON,
    /// and is never shown to a person by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Value>,
    /// One plain sentence for a person: what the state means for them and
    /// what to do, if anything. At most [`HEALTH_SUMMARY_MAX_CHARS`] Unicode
    /// scalar values, no control characters or line breaks, no JSON (`{` or
    /// `[`), and no backticks except one `ck …` command in backticks at the
    /// end. The daemon drops a summary that breaks the rule and still counts
    /// the rest of the report. A healthy module usually sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// The longest health `summary` the daemon relays, in Unicode scalar values.
pub const HEALTH_SUMMARY_MAX_CHARS: usize = 200;

/// Maximum JSON bytes for the `causes` array the daemon relays. It drops whole
/// entries from the end to stay within this limit.
pub const HEALTH_CAUSES_MAX_BYTES: usize = 4_096;

/// A `health.check` reply, optionally carrying facts for translated readers.
/// Send a `summary` in the report too, for readers that do not use causes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct HealthAnswer {
    op: HealthAnswerOp,
    #[serde(flatten)]
    report: HealthReport,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_health_causes"
    )]
    causes: Option<Causes>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum HealthAnswerOp {
    #[serde(rename = "health.check")]
    Check,
}

fn read_health_causes<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Option<Causes>, D::Error> {
    let causes = Value::deserialize(decoder)?;
    Ok(Causes::from_object(
        &serde_json::json!({ "causes": causes }),
    ))
}

impl HealthAnswer {
    pub fn new(report: HealthReport) -> Self {
        Self {
            op: HealthAnswerOp::Check,
            report,
            causes: None,
        }
    }

    #[must_use]
    pub fn with_causes(mut self, causes: Option<Causes>) -> Self {
        self.causes = causes;
        self
    }

    pub fn report(&self) -> &HealthReport {
        &self.report
    }

    pub fn report_mut(&mut self) -> &mut HealthReport {
        &mut self.report
    }

    pub fn causes(&self) -> Option<&Causes> {
        self.causes.as_ref()
    }

    pub fn into_parts(self) -> (HealthReport, Option<Causes>) {
        (self.report, self.causes)
    }
}

impl From<HealthReport> for HealthAnswer {
    fn from(report: HealthReport) -> Self {
        Self::new(report)
    }
}

impl HealthReport {
    pub fn ok() -> Self {
        Self {
            status: HealthStatus::Ok,
            detail: None,
            metrics: None,
            summary: None,
        }
    }

    /// Set or clear `summary`, the plain sentence shown to people.
    #[must_use]
    pub fn with_summary(mut self, summary: Option<String>) -> Self {
        self.summary = summary;
        self
    }
}

/// subc-to-module channel-0 control RPC body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op")]
// RouteBind carries the complete bind metadata, while HealthCheck is a marker;
// preserving the direct wire shape is more useful than boxing every bind field.
#[allow(clippy::large_enum_variant)]
pub enum ModuleControlRequest {
    #[serde(rename = "route.bind")]
    RouteBind {
        route_channel: u16,
        epoch: u32,
        target: RouteTarget,
        identity: BindIdentity,
        /// The daemon's attestation of the consumer, and the only field here a
        /// provider may grant privilege on.
        ///
        /// `Reserved` is minted at exactly one place in the daemon, on the branch
        /// where the consumer's launch nonce matched a supervised spawn — the
        /// function that checks is the function that mints, so the value cannot
        /// exist without the check having run. That property is what a provider is
        /// relying on, and it is the reason to key authority on this rather than on
        /// `identity`, which is client-supplied and unattested (see BindIdentity).
        ///
        /// Absent means the daemon made no attestation, which is not the same as a
        /// denial: it is the shape a pre-attestation peer sends. Treat it as
        /// unattested rather than as trusted-by-default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<Principal>,
        /// Consumer-declared reverse-request families and provider-contract
        /// capabilities for the route. For example, `content/v1` declares that
        /// the consumer understands the tool-provider content result format.
        /// This remains an unverified declaration that grants nothing; a provider
        /// that over-trusts it may still send reverse requests that later time
        /// out or deny. Providers must treat an absent field as no declared
        /// capability. The vocabulary is open strings; known MCP method-family
        /// values today are "elicitation", "sampling", and "roots".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        consumer_capabilities: Option<Vec<String>>,
        /// The versions of provider roles the consumer speaks on this route,
        /// role name to version (`{"tool-provider": "v1"}`), copied from the
        /// consumer's `route.open` unchanged. Like `consumer_capabilities` it
        /// is the consumer's unverified declaration and grants nothing; a
        /// provider uses it to choose which version of a role's wire shape to
        /// speak. The daemon has checked it with [`validate_role_versions`] and
        /// never sends an empty map. Absent means the consumer declared none:
        /// a legacy consumer, or a daemon that predates the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_versions: Option<BTreeMap<String, String>>,
        /// Opaque admission facts supplied by the configured carrier module.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admission_facts: Option<Value>,
        /// The daemon's stamp of the scope the route was admitted under, taken
        /// from the owner's synced record at admission. Like `principal`, it is
        /// the daemon's, never the opener's: a provider may act on it (on
        /// `owner_authorized`, `delegates` and `agent_id` together), and must
        /// treat it as fixed for the route's life, because a change that
        /// revokes authority closes the route.
        ///
        /// Absent means the route was opened without a scope, or by a daemon
        /// that predates scopes. A provider that needs a scope refuses the bind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<ScopeStamp>,
        /// The daemon-derived mode, sent only to targets declaring
        /// [`crate::call_mode::CALL_MODES_CAPABILITY`]. If absent, readers derive
        /// the mode from `scope` with [`crate::call_mode::derive_call_mode`].
        /// Providers must refuse an unknown mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_mode: Option<CallMode>,
    },
    #[serde(rename = "health.check")]
    HealthCheck {},
}

/// One-way subc-to-module channel-0 control command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op")]
pub enum ModuleControlCommand {
    #[serde(rename = "module.draining")]
    Draining {
        reason: RouteCloseReason,
        /// Absolute Unix-millisecond deadline for this drain.
        ///
        /// WALL CLOCK, WHILE THE DAEMON ENFORCES THE CEILING ON A
        /// SUSPEND-EXCLUDING MONOTONIC CLOCK (`Instant`, supervise.rs). Both
        /// processes share one host so `CLOCK_REALTIME` agrees exactly, and the
        /// two clocks diverge only across host sleep: `Instant` stops, wall does
        /// not. So a module that sleeps mid-drain wakes to a deadline further in
        /// the past than the daemon's own ceiling, computes LESS remaining time
        /// than it has, and seals early.
        ///
        /// That direction is deliberate and is the safe one — a module stopping
        /// early loses nothing, since the daemon kills at its own ceiling
        /// regardless. The reverse (a module believing it has time the daemon
        /// has already spent) is the failure this ordering avoids. A module must
        /// therefore treat this as "no later than", never as a grant.
        deadline_ms: u64,
    },
    /// Sent only to modules that declared [`LIVE_UPGRADE_CAPABILITY`].
    #[serde(rename = "module.upgrading")]
    Upgrading {
        /// Absolute Unix-millisecond reconnect deadline. Convert it once on
        /// receipt to a monotonic deadline and treat it as a ceiling, not a grant.
        reconnect_by_ms: u64,
    },
}

/// Opt-in to staying alive and reconnecting across an in-place daemon upgrade.
pub const LIVE_UPGRADE_CAPABILITY: &str = "live-upgrade/v1";

/// Opt-in to the `daemon_shutdown` reason in `module.draining` on a supervised primary.
pub const DRAIN_DAEMON_SHUTDOWN_CAPABILITY: &str = "drain-daemon-shutdown/v1";

/// Also report `module.drain_ready` after an accepting `daemon_shutdown` notice
/// on the supervised primary, once running tool calls are finished or handed back.
pub const DRAIN_DAEMON_SHUTDOWN_V2_CAPABILITY: &str = "drain-daemon-shutdown/v2";

/// Opt-in to keeping route admission open during a module restart's long-work phase.
pub const ACCEPTING_DRAIN_CAPABILITY: &str = "accepting-drain/v1";

/// Module-to-daemon channel-0 request and acknowledgement op.
pub const MODULE_DRAIN_READY_OP: &str = "module.drain_ready";

/// Empty request and acknowledgement body for `module.drain_ready`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ModuleDrainReady {
    #[serde(rename = "module.drain_ready")]
    Ready {},
}

/// A daemon that accepts work summaries during an accepting drain advertises this in HELLO_ACK.
pub const DRAIN_WAITING_CAPABILITY: &str = "drain-waiting/v1";
pub const MODULE_DRAIN_WAITING_OP: &str = "module.drain_waiting";
pub const DRAIN_NOT_ACCEPTING: &str = "drain_not_accepting";
pub const DRAIN_WAITING_MAX_ROWS: usize = 16;

/// One step still running, without a name, title or identifier.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DrainWaitingWork {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Age of this step at the time of the report, not a wall clock timestamp.
    pub since_ms: u64,
}

impl DrainWaitingWork {
    pub fn new(kind: impl Into<String>, since_ms: u64) -> Self {
        Self {
            kind: kind.into(),
            phase: None,
            since_ms,
        }
    }

    pub fn with_phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = Some(phase.into());
        self
    }
}

/// Replace the current work summary on the reporting module's primary connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ModuleDrainWaiting {
    op: DrainWaitingOp,
    /// At most 16 steps in order of decreasing age.
    pub waiting: Vec<DrainWaitingWork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<u64>,
}

impl ModuleDrainWaiting {
    pub fn new(waiting: Vec<DrainWaitingWork>, more: Option<u64>) -> Self {
        Self {
            op: DrainWaitingOp::Report,
            waiting,
            more,
        }
    }
}

/// Acknowledgement of a work summary; has no effect on route admission.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op")]
#[non_exhaustive]
pub enum ModuleDrainWaitingReply {
    #[serde(rename = "module.drain_waiting")]
    Recorded {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum DrainWaitingOp {
    #[serde(rename = "module.drain_waiting")]
    Report,
}

/// Module-to-daemon channel-0 op with which a supervised module asks the daemon
/// to restart it. See [`ModuleRestartSelf`].
pub const MODULE_RESTART_SELF_OP: &str = "module.restart_self";

/// The longest [`ModuleRestartSelf::reason`] the daemon accepts, in bytes.
pub const RESTART_SELF_REASON_MAX_BYTES: usize = 64;

/// The module would declare other settings now than it did at its start.
pub const RESTART_SELF_DECLARATION_CHANGED: &str = "declaration_changed";

/// A person granted the module a permission that only a new process can use.
pub const RESTART_SELF_OS_PERMISSION_GRANTED: &str = "os_permission_granted";

/// The refusal code for a registered module that may not ask right now. The
/// error's `detail.reason` is `candidate`, `draining` or `stopping`.
pub const RESTART_SELF_REFUSED: &str = "restart_self_refused";

/// Ask the daemon for one planned restart of the calling module. The daemon
/// takes the module from the connection and decides when to restart it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ModuleRestartSelf {
    op: ModuleRestartSelfOp,
    /// Why, in the module's own words. An open string of at most
    /// [`RESTART_SELF_REASON_MAX_BYTES`] bytes, such as
    /// [`RESTART_SELF_DECLARATION_CHANGED`] or [`RESTART_SELF_OS_PERMISSION_GRANTED`].
    pub reason: String,
}

impl ModuleRestartSelf {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            op: ModuleRestartSelfOp::Op,
            reason: reason.into(),
        }
    }
}

/// The answer to a [`ModuleRestartSelf`] that the daemon accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModuleRestartSelfReply {
    op: ModuleRestartSelfOp,
    pub state: ModuleRestartSelfState,
}

impl ModuleRestartSelfReply {
    pub fn new(state: ModuleRestartSelfState) -> Self {
        Self {
            op: ModuleRestartSelfOp::Op,
            state,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModuleRestartSelfState {
    /// The daemon restarts the module when nothing stands in the way. Until
    /// then the module goes on working and must not exit by itself.
    Scheduled,
    /// A state from a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ModuleRestartSelfOp {
    #[serde(rename = "module.restart_self")]
    Op,
}

/// `module.draining` with the accepting-phase marker, sent only to opted-in modules.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op")]
pub enum AcceptingDrainCommand {
    #[serde(rename = "module.draining")]
    Draining {
        reason: RouteCloseReason,
        /// Absolute Unix-millisecond ceiling for the accepting phase.
        deadline_ms: u64,
        accepting: bool,
    },
}

/// Module-to-subc channel-0 response body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op")]
pub enum ModuleControlResponse {
    /// ACK-only success. Rejections use the `FrameType::Error` lane.
    #[serde(rename = "route.bind")]
    RouteBindAck {},
    #[serde(rename = "health.check")]
    HealthCheck {
        status: HealthStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metrics: Option<Value>,
        /// See [`HealthReport::summary`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
}

/// Module-originated channel-0 control RPC body.
///
/// This is intentionally separate from [`ModuleControlRequest`]: that enum is the
/// daemon-to-module direction (`route.bind`, `health.check`), while these bodies
/// are sent by an already-registered module to subc on a `REQUEST` frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op")]
#[non_exhaustive]
#[allow(deprecated)]
pub enum ModuleControlRequestFromModule {
    #[serde(rename = "app.launch_suspended")]
    AppLaunchSuspended(AppLaunchSuspended),
    #[serde(rename = "app.launch_settled")]
    AppLaunchSettled(AppLaunchSettled),
    /// Ask the daemon whether a stored source may still open its route.
    #[serde(rename = "route.authorize")]
    RouteAuthorize {
        principal: Principal,
        scope: crate::scope::RouteAuthorizeScope,
        target: String,
        expected: crate::scope::RouteAuthorizeExpected,
    },
    #[serde(rename = "catalog.update")]
    CatalogUpdate {
        provides: Vec<ProviderRole>,
        /// An attested replacement for the static capability declaration emitted
        /// by the module's current manifest. `None` preserves the prior
        /// declaration so existing role-only catalog updates remain byte-identical.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<CapabilityDeclarations>,
        /// Updates readiness without re-registering. `None` leaves it unchanged.
        ///
        /// Both directions are allowed, but repeatedly flapping readiness looks
        /// like a restart storm to callers and is a defect in the module.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready: Option<bool>,
    },
    /// Replace the complete role-declaration map; an empty object clears it.
    #[serde(rename = "catalog.update_role_declarations")]
    CatalogUpdateRoleDeclarations {
        /// Kept raw so malformed maps receive a reasoned daemon refusal rather
        /// than being dropped by the manifest's lenient HELLO decoding.
        #[serde(deserialize_with = "Value::deserialize")]
        role_declarations: Value,
    },
    #[serde(rename = "supervisor.live_roots")]
    LiveRoots {},
    #[deprecated(
        note = "The daemon no longer serves policy_root.get; permissions come from shared permission records now. Kept for wire compatibility."
    )]
    #[serde(rename = "policy_root.get")]
    PolicyRoot(crate::policy_root::GetPolicyRoot),
    #[deprecated(
        note = "The daemon no longer serves policy_root.rotate; permissions come from shared permission records now. Kept for wire compatibility."
    )]
    #[serde(rename = "policy_root.rotate")]
    PolicyRootRotate(crate::policy_root::RotatePolicyRoot),
    /// Attribute agent-requested command roots to the declaring module.
    /// Only the module's supervised connection may send this operation.
    /// `known`, when present, replaces its complete live root set. The reply
    /// is an empty object; invalid roots are ignored independently.
    #[serde(rename = "supervisor.agent_commands")]
    AgentCommands {
        started: Vec<AgentCommandRoot>,
        finished: Vec<AgentCommandFinished>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known: Option<Vec<AgentCommandRoot>>,
    },
    /// Register this module's full scope set. The owner is the module whose
    /// registered connection sends it; nothing in the body names the owner.
    /// Per-record refusals come back in the reply; a refusal of the whole sync
    /// (not the owner's sync authority, a stale generation, a bound exceeded)
    /// is an `Error` frame and changes nothing.
    #[serde(rename = "scope.sync")]
    ScopeSync {
        generation: u64,
        scopes: Vec<ScopeRecord>,
    },
    /// Change selected scopes after the daemon accepts a full `scope.sync` from
    /// this connection. Shares the full sync's generation sequence. Unlike a
    /// full sync, omitting a scope does not end it; expiry processing still runs.
    /// A whole-call refusal is an `Error` frame and changes nothing.
    #[serde(rename = "scope.apply")]
    ScopeApply {
        generation: u64,
        upsert: Vec<ScopeRecord>,
        end: Vec<ScopeEnd>,
    },
    /// Read one scope's current state.
    #[serde(rename = "scope.describe")]
    ScopeDescribe {
        owner: Principal,
        #[serde(rename = "ref")]
        scope_ref: String,
    },
    /// Deliver fleet setting records with the fleet's device keys. The reply
    /// is a [`crate::fleet_settings::FleetDeliverResponse`].
    #[serde(rename = "config.fleet_deliver")]
    FleetDeliver(crate::fleet_settings::FleetDeliverRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppLaunchSuspended {
    pub image: String,
    pub arguments: Vec<String>,
    pub working_directory: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppLaunchSuspendedReply {
    pub launch_id: String,
    pub pid: u32,
    /// Windows process creation FILETIME, in 100 ns ticks since 1601 UTC.
    pub creation_time: u64,
    /// Non-inheritable handle value in the module's process, not the daemon's.
    pub process_handle: u64,
    /// Non-inheritable handle value in the module's process, not the daemon's.
    pub thread_handle: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppLaunchSettled {
    pub launch_id: String,
    pub outcome: AppLaunchOutcome,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppLaunchOutcome {
    Resumed,
    Terminated,
}

/// A command's PID and kernel start time in milliseconds since the Unix epoch.
/// Obtain the time through `subc_os::process_start_time_ms`, not a wall clock.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct AgentCommandRoot {
    pub pid: u32,
    pub start_time_ms: u64,
}

/// A completed declared root. CPU includes reaped descendants where available.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCommandFinished {
    pub pid: u32,
    pub start_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms: Option<u64>,
}

/// Counts of routes for one canonical project root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveRoot {
    pub project_root: std::path::PathBuf,
    pub bound: u64,
    pub pending: u64,
}

/// subc's channel-0 response body for module-originated control RPCs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op")]
// ScopeDescribe carries a complete stamp. Keep its public fields inline to
// preserve the response construction API instead of boxing a single variant.
#[allow(clippy::large_enum_variant)]
#[allow(deprecated)]
pub enum ModuleControlResponseToModule {
    #[serde(rename = "catalog.update")]
    CatalogUpdate {},
    #[serde(rename = "catalog.update_role_declarations")]
    CatalogUpdateRoleDeclarations {},
    #[serde(rename = "supervisor.live_roots")]
    LiveRoots {
        roots: Vec<LiveRoot>,
        unknown_root_bindings: u64,
        total_bindings: u64,
    },
    #[deprecated(
        note = "The daemon no longer serves policy_root.get; permissions come from shared permission records now. Kept for wire compatibility."
    )]
    #[serde(rename = "policy_root.get")]
    PolicyRoot(crate::policy_root::PolicyRoot),
    #[deprecated(
        note = "The daemon no longer serves policy_root.rotate; permissions come from shared permission records now. Kept for wire compatibility."
    )]
    #[serde(rename = "policy_root.rotate")]
    PolicyRootRotate(crate::policy_root::PolicyRootChange),
    #[serde(rename = "scope.sync")]
    ScopeSync {
        generation: u64,
        results: Vec<ScopeRecordResult>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ended: Vec<ScopeEnded>,
    },
    #[serde(rename = "scope.apply")]
    ScopeApply {
        generation: u64,
        results: Vec<ScopeRecordResult>,
        end_results: Vec<ScopeEndResult>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ended: Vec<ScopeEnded>,
    },
    #[serde(rename = "scope.describe")]
    ScopeDescribe {
        status: ScopeStatus,
        /// The live epoch, or for `ended` the most recent epoch that ended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_epoch: Option<u64>,
        daemon_incarnation: String,
        /// Whether the owner has synced since this daemon incarnation started.
        owner_synced: bool,
        /// Whether the owner is a module in the daemon's supervised roster.
        owner_configured: bool,
        /// The stamp fields, present only when `status` is `live`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<ScopeStamp>,
    },
}

/// A module's channel-0 request to confirm one in-flight write with the person.
///
/// This standalone body keeps the existing exhaustive module-control enums
/// unchanged. The daemon validates the summary and the asking connection's
/// permission before showing a prompt; constructing a request grants nothing.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorConfirmRequest {
    op: OperatorConfirmOp,
    pub summary: String,
    /// Display-only facts. Unexpected or unrecognised values never refuse the request.
    #[serde(
        default,
        deserialize_with = "operator_words",
        skip_serializing_if = "Option::is_none"
    )]
    pub words: Option<Value>,
    /// The caller's route channel as seen on the asking module's connection.
    pub route_channel: u16,
    /// The epoch of that route on the asking module's connection.
    pub route_epoch: u32,
    /// What the asking module says it is confirming. Absent (an older module)
    /// means the same as an unrecognised kind: no confirmation shortcut. Only
    /// [`OperatorConfirmKind::Operation`] can be approved without a prompt.
    /// [`OperatorConfirmKind::Enrollment`] prompts unless the daemon refuses
    /// it before prompting, such as under `dangerous_from_terminal = refuse`
    /// on a route not opened by the trusted desktop app or a production phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OperatorConfirmKind>,
    /// The management operation being confirmed, by the asking module's own
    /// name for it. Meaningful only with [`OperatorConfirmKind::Operation`];
    /// absent means no confirmation shortcut. The daemon may skip the prompt
    /// only when the manifest lists this name in `confirm_operations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// A present value, even JSON null, selects the review path. The daemon
    /// checks permission and route before parsing the review's shape.
    #[serde(
        default,
        deserialize_with = "present_review",
        skip_serializing_if = "Option::is_none"
    )]
    pub review: Option<Value>,
    /// The pairing that the person confirms with this question. Only from Connected Devices,
    /// and only to a service that lists [`TAKE_OVER_OP`](crate::approver::TAKE_OVER_OP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_pairing: Option<crate::approver::ApproverPairing>,
    /// The fingerprint of the approval key of Alfonso on this computer that the person
    /// confirms with this question, 64 lowercase hex digits. After the yes, the service takes
    /// exactly this key if it is offered within ten minutes. Rules as for `approver_pairing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_key: Option<String>,
    /// Where the question must be answered. Absent means wherever the service
    /// may ask, paired devices included.
    ///
    /// With [`OperatorConfirmAnswerAt::ThisComputer`] only this computer's own
    /// prompt can answer, no confirmation shortcut applies, and the reply
    /// carries [`OperatorConfirmReply::answered_at`] and
    /// [`OperatorConfirmReply::interactive`]. The service refuses any other
    /// value, and this member together with `review`, as
    /// `invalid_control_body` before anybody is asked. Send it only to a
    /// service that advertises [`OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY`].
    #[serde(
        default,
        deserialize_with = "present_answer_at",
        skip_serializing_if = "Option::is_none"
    )]
    pub answer_at: Option<OperatorConfirmAnswerAt>,
}

impl OperatorConfirmRequest {
    /// A request without any optional member, whose bytes match what modules
    /// sent before those members existed.
    pub fn new(summary: impl Into<String>, route_channel: u16, route_epoch: u32) -> Self {
        Self {
            op: OperatorConfirmOp::Confirm,
            summary: summary.into(),
            words: None,
            route_channel,
            route_epoch,
            kind: None,
            operation: None,
            review: None,
            approver_pairing: None,
            approver_key: None,
            answer_at: None,
        }
    }

    /// Set or clear `kind`.
    #[must_use]
    pub fn with_kind(mut self, kind: Option<OperatorConfirmKind>) -> Self {
        self.kind = kind;
        self
    }

    /// Set or clear `operation`.
    #[must_use]
    pub fn with_operation(mut self, operation: Option<String>) -> Self {
        self.operation = operation;
        self
    }

    /// Attach a review after checking the current connection's HELLO_ACK capability.
    #[must_use]
    pub fn with_review(mut self, review: OperatorReview) -> Self {
        self.review = Some(
            serde_json::to_value(review).expect("review contains only JSON strings and arrays"),
        );
        self
    }

    /// Ask only at this computer. Check
    /// [`OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY`] on the current connection first.
    #[must_use]
    pub fn with_answer_at_this_computer(mut self) -> Self {
        self.answer_at = Some(OperatorConfirmAnswerAt::ThisComputer);
        self
    }
}

fn operator_words<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(d)?;
    // Keep an unreadable value distinct from an absent field for the daemon's log.
    Ok(Some(serde_json::from_str(raw.get()).unwrap_or(Value::Null)))
}

#[test]
fn prompt_words_are_additive_and_do_not_change_summary_validation() {
    let sample = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vectors/operator-confirm-words-v1/confirm.json"
    ));
    let request: OperatorConfirmRequest = serde_json::from_str(sample).unwrap();
    assert_eq!(request.summary, "reset the cache");
    assert_eq!(
        request.words,
        Some(serde_json::json!({"code":"ask_reset_cache"}))
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        serde_json::from_str::<Value>(sample).unwrap()
    );
    let mut invalid = serde_json::to_value(request).unwrap();
    invalid.as_object_mut().unwrap().remove("summary");
    assert!(serde_json::from_value::<OperatorConfirmRequest>(invalid).is_err());
    let overflow = sample.replace("\"ask_reset_cache\"", "1e9999");
    let request: OperatorConfirmRequest = serde_json::from_str(&overflow).unwrap();
    assert_eq!(request.summary, "reset the cache");
    assert_eq!(request.words, Some(Value::Null));
}

fn present_review<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

// A JSON null must fail to decode. Read as an absent member, it would let the
// question go to every paired device.
fn present_answer_at<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<OperatorConfirmAnswerAt>, D::Error> {
    OperatorConfirmAnswerAt::deserialize(d).map(Some)
}

/// Where an [`OperatorConfirmRequest`] must be answered, and where it was
/// answered in an [`OperatorConfirmReply`].
///
/// An unknown value decodes as [`OperatorConfirmAnswerAt::Unknown`] and keeps
/// its spelling, so that the service can refuse the request instead of asking
/// somewhere the module didn't mean.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperatorConfirmAnswerAt {
    /// This computer's own prompt: Touch ID or the password on macOS, Windows
    /// Hello or the password on Windows, polkit or the password in a terminal
    /// on Linux.
    ThisComputer,
    Unknown(String),
}

impl Serialize for OperatorConfirmAnswerAt {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::ThisComputer => "this_computer",
            Self::Unknown(value) => value,
        })
    }
}

impl<'de> Deserialize<'de> for OperatorConfirmAnswerAt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "this_computer" => Self::ThisComputer,
            value => Self::Unknown(value.to_owned()),
        })
    }
}

/// The `kind` of an [`OperatorConfirmRequest`].
///
/// A value from a newer module decodes as [`OperatorConfirmKind::Unknown`],
/// keeping its spelling, rather than failing to decode. Only an explicit
/// `operation` can qualify for the confirmation shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorConfirmKind {
    /// A named management operation. It can skip the prompt only when the
    /// manifest lists it in `confirm_operations`.
    Operation,
    /// Pairing or enrolling a device or credential. Prompts unless refused
    /// before prompting, including under `dangerous_from_terminal = refuse`
    /// on a route not opened by the trusted desktop app or a production phone.
    Enrollment,
    Unknown(String),
}

impl Serialize for OperatorConfirmKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Operation => "operation",
            Self::Enrollment => "enrollment",
            Self::Unknown(value) => value,
        })
    }
}

impl<'de> Deserialize<'de> for OperatorConfirmKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "operation" => Self::Operation,
            "enrollment" => Self::Enrollment,
            value => Self::Unknown(value.to_owned()),
        })
    }
}

/// A successful channel-0 reply to an [`OperatorConfirmRequest`].
///
/// Only `outcome: "confirmed"` confirms the write. Refusals use [`crate::ErrorBody`]
/// instead. Readers must not treat an unknown outcome as confirmation.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorConfirmReply {
    op: OperatorConfirmOp,
    pub outcome: String,
    /// A caller must check both binding fields before accepting a review confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_on: Option<OperatorReviewAnsweredOn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Where the question was answered. Present only when the request had
    /// `answer_at`. Its absence proves nothing about the person: an older
    /// service ignores the member and may have asked a paired phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<OperatorConfirmAnswerAt>,
    /// `true` only when a person confirmed in a prompt that this computer
    /// really showed. `false` when the yes came from anything else, or when
    /// the service can't tell. Present only together with `answered_at`; read
    /// an absent value as `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
}

impl OperatorConfirmReply {
    pub fn confirmed() -> Self {
        Self {
            op: OperatorConfirmOp::Confirm,
            outcome: "confirmed".to_string(),
            request_id: None,
            review_digest: None,
            answered_on: None,
            device: None,
            answered_at: None,
            interactive: None,
        }
    }

    /// Confirm a request that had to be answered at this computer.
    pub fn confirmed_at_this_computer(interactive: bool) -> Self {
        Self {
            answered_at: Some(OperatorConfirmAnswerAt::ThisComputer),
            interactive: Some(interactive),
            ..Self::confirmed()
        }
    }

    /// Confirm a review. Supply a device for `paired_device` and `this_device` only.
    pub fn confirmed_review(
        request_id: String,
        review_digest: String,
        answered_on: OperatorReviewAnsweredOn,
        device: Option<String>,
    ) -> Self {
        Self {
            request_id: Some(request_id),
            review_digest: Some(review_digest),
            answered_on: Some(answered_on),
            device,
            ..Self::confirmed()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OperatorReviewAnsweredOn {
    Desktop,
    PairedDevice,
    ThisDevice,
}

// A required, single-valued field both emits the op and refuses a missing or
// different op when decoding, without exposing a caller-editable tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum OperatorConfirmOp {
    #[serde(rename = "operator.confirm")]
    Confirm,
}

/// Availability hints for review surfaces, not guarantees of device eligibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OperatorReviewReadyReply {
    op: OperatorReviewReadyOp,
    pub desktop: bool,
    pub paired_devices: bool,
}

impl OperatorReviewReadyReply {
    pub fn new(desktop: bool, paired_devices: bool) -> Self {
        Self {
            op: OperatorReviewReadyOp::Op,
            desktop,
            paired_devices,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum OperatorReviewReadyOp {
    #[serde(rename = "operator.review_ready")]
    Op,
}

impl From<HealthReport> for ModuleControlResponse {
    fn from(report: HealthReport) -> Self {
        Self::HealthCheck {
            status: report.status,
            detail: report.detail,
            metrics: report.metrics,
            summary: report.summary,
        }
    }
}

impl ModuleControlResponse {
    pub fn health_report(&self) -> Option<HealthReport> {
        match self {
            Self::HealthCheck {
                status,
                detail,
                metrics,
                summary,
            } => Some(HealthReport {
                status: *status,
                detail: detail.clone(),
                metrics: metrics.clone(),
                summary: summary.clone(),
            }),
            Self::RouteBindAck {} => None,
        }
    }
}

/// Module-to-subc channel-0 push body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op")]
pub enum ModuleControlPush {
    #[serde(rename = "route.status")]
    RouteStatus {
        route_channel: u16,
        route_epoch: u32,
        status: String,
    },
}

/// The wire name of the `role_versions` field on `route.open` and
/// `route.bind`, for the `detail.field` of the `invalid_request` error that
/// refuses a malformed one.
pub const ROLE_VERSIONS_FIELD: &str = "role_versions";

/// Most entries a `role_versions` map may hold.
pub const MAX_ROLE_VERSIONS: usize = 8;

/// The longest role name accepted in `role_versions`, in bytes.
pub const MAX_ROLE_NAME_LEN: usize = 64;

/// Why a `role_versions` map was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoleVersionsError {
    /// The map has more than [`MAX_ROLE_VERSIONS`] entries.
    TooMany { count: usize },
    /// A role name is not lowercase ASCII letters and digits in words joined
    /// by single hyphens (`tool-provider`), or is longer than
    /// [`MAX_ROLE_NAME_LEN`] bytes.
    InvalidRole { role: String },
    /// A version is not `v` followed by a positive integer without leading
    /// zeros (`v1`, `v12`).
    InvalidVersion { role: String, version: String },
}

impl RoleVersionsError {
    /// The request field the error is about: always [`ROLE_VERSIONS_FIELD`].
    pub fn field(&self) -> &'static str {
        ROLE_VERSIONS_FIELD
    }
}

impl std::fmt::Display for RoleVersionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooMany { count } => write!(
                f,
                "{ROLE_VERSIONS_FIELD} has {count} entries; at most {MAX_ROLE_VERSIONS} are allowed"
            ),
            Self::InvalidRole { role } => write!(
                f,
                "{ROLE_VERSIONS_FIELD} names role {role:?}, which is not lowercase letters and \
                 digits in words joined by '-', at most {MAX_ROLE_NAME_LEN} bytes"
            ),
            Self::InvalidVersion { role, version } => write!(
                f,
                "{ROLE_VERSIONS_FIELD} gives role {role:?} version {version:?}, which is not 'v' \
                 followed by a positive integer without leading zeros"
            ),
        }
    }
}

impl std::error::Error for RoleVersionsError {}

/// Check a `role_versions` map: at most [`MAX_ROLE_VERSIONS`] entries, each
/// role name matching `^[a-z0-9]+(-[a-z0-9]+)*$` in at most
/// [`MAX_ROLE_NAME_LEN`] bytes, and each version matching `^v[1-9][0-9]*$`.
///
/// The daemon refuses a `route.open` that fails this, so a consumer can run
/// the same check before sending. An empty map passes; the daemon treats it
/// as no declaration at all.
pub fn validate_role_versions(
    role_versions: &BTreeMap<String, String>,
) -> Result<(), RoleVersionsError> {
    if role_versions.len() > MAX_ROLE_VERSIONS {
        return Err(RoleVersionsError::TooMany {
            count: role_versions.len(),
        });
    }
    for (role, version) in role_versions {
        if !is_role_name(role) {
            return Err(RoleVersionsError::InvalidRole { role: role.clone() });
        }
        if !is_role_version(version) {
            return Err(RoleVersionsError::InvalidVersion {
                role: role.clone(),
                version: version.clone(),
            });
        }
    }
    Ok(())
}

fn is_role_name(role: &str) -> bool {
    !role.is_empty()
        && role.len() <= MAX_ROLE_NAME_LEN
        && role.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn is_role_version(version: &str) -> bool {
    let bytes = version.as_bytes();
    bytes.len() >= 2
        && bytes[0] == b'v'
        && (b'1'..=b'9').contains(&bytes[1])
        && bytes[2..].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_wire_ignores_additive_members() {
        let request: PresenceRequest = serde_json::from_value(serde_json::json!({
            "op": "presence.request",
            "request_id": "opaque",
            "device": "0123456789abcdef0123456789abcdef",
            "summary": "Change the setting",
            "asked_by": "Settings",
            "expires_at_ms": 1796688000000_u64,
            "future": {"nested": true}
        }))
        .unwrap();
        assert_eq!(request.summary, "Change the setting");
        assert_eq!(request.expires_at_ms, 1796688000000);
        let reply: PresenceReply = serde_json::from_value(serde_json::json!({
            "op": "presence.request", "outcome": "unavailable", "reason": "not_connected",
            "future": true
        }))
        .unwrap();
        assert_eq!(reply.outcome, PresenceOutcome::Unavailable);
        assert_eq!(reply.reason.as_deref(), Some("not_connected"));
        assert!(serde_json::from_value::<PresenceReply>(serde_json::json!({
            "op": "presence.request", "outcome": "new_outcome"
        }))
        .is_err());
    }

    #[test]
    fn any_device_presence_wire_requires_true_and_forbids_device() {
        let request = AnyDevicePresenceRequest::new(
            "opaque".into(),
            "Fixture Computer".into(),
            "Change the setting".into(),
            "Settings".into(),
            1796688000000,
        );
        let mut wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["any_device"], true);
        assert!(wire.get("device").is_none());
        wire["future"] = serde_json::json!({"nested":true});
        assert_eq!(
            serde_json::from_value::<AnyDevicePresenceRequest>(wire.clone()).unwrap(),
            request
        );
        wire["any_device"] = false.into();
        assert!(serde_json::from_value::<AnyDevicePresenceRequest>(wire.clone()).is_err());
        wire["any_device"] = true.into();
        wire["device"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<AnyDevicePresenceRequest>(wire).is_err());
    }

    #[test]
    fn restart_self_names_a_reason_and_never_a_module() {
        for (reason, wire) in [
            (
                RESTART_SELF_DECLARATION_CHANGED,
                r#"{"op":"module.restart_self","reason":"declaration_changed"}"#,
            ),
            (
                RESTART_SELF_OS_PERMISSION_GRANTED,
                r#"{"op":"module.restart_self","reason":"os_permission_granted"}"#,
            ),
        ] {
            let request = ModuleRestartSelf::new(reason);
            assert_eq!(serde_json::to_string(&request).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<ModuleRestartSelf>(wire).unwrap(),
                request
            );
        }
        for refused in [
            r#"{"op":"module.restart_self"}"#,
            r#"{"op":"module.restart_self","reason":"x","module_id":"other"}"#,
            r#"{"op":"module.drain_ready","reason":"x"}"#,
        ] {
            assert!(serde_json::from_str::<ModuleRestartSelf>(refused).is_err());
        }

        let wire = r#"{"op":"module.restart_self","state":"scheduled"}"#;
        let reply = ModuleRestartSelfReply::new(ModuleRestartSelfState::Scheduled);
        assert_eq!(serde_json::to_string(&reply).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<ModuleRestartSelfReply>(wire).unwrap(),
            reply
        );
        let newer = r#"{"op":"module.restart_self","state":"later","at_ms":1}"#;
        assert_eq!(
            serde_json::from_str::<ModuleRestartSelfReply>(newer)
                .unwrap()
                .state,
            ModuleRestartSelfState::Unknown
        );
    }

    #[test]
    fn accepting_drain_wire_bodies_are_additive() {
        let wire = br#"{"op":"module.drain_ready"}"#;
        assert_eq!(
            serde_json::to_vec(&ModuleDrainReady::Ready {}).unwrap(),
            wire
        );
        assert_eq!(
            serde_json::from_slice::<ModuleDrainReady>(wire).unwrap(),
            ModuleDrainReady::Ready {}
        );
        assert!(serde_json::from_slice::<ModuleDrainReady>(
            br#"{"op":"module.drain_ready","module_id":"other"}"#
        )
        .is_err());
        let accepting = AcceptingDrainCommand::Draining {
            reason: RouteCloseReason::Restart,
            deadline_ms: 1000,
            accepting: true,
        };
        let notice = serde_json::to_vec(&accepting).unwrap();
        assert_eq!(
            notice,
            br#"{"op":"module.draining","reason":"restart","deadline_ms":1000,"accepting":true}"#
        );
        let legacy = ModuleControlCommand::Draining {
            reason: RouteCloseReason::Restart,
            deadline_ms: 1000,
        };
        assert_eq!(
            serde_json::from_slice::<ModuleControlCommand>(&notice).unwrap(),
            legacy
        );
        assert_eq!(
            serde_json::to_vec(&legacy).unwrap(),
            br#"{"op":"module.draining","reason":"restart","deadline_ms":1000}"#
        );
    }

    #[test]
    fn health_check_summary_is_additive_and_omitted_when_absent() {
        // The bytes a module sent before `summary` existed.
        let without = br#"{"op":"health.check","status":"degraded","detail":"queue 3"}"#;
        let decoded = serde_json::from_slice::<ModuleControlResponse>(without).unwrap();
        let report = decoded.health_report().unwrap();
        assert_eq!(report.summary, None);
        assert_eq!(
            serde_json::to_vec(&ModuleControlResponse::from(report)).unwrap(),
            without
        );

        let report = HealthReport {
            status: HealthStatus::Degraded,
            detail: Some("queue 3".to_string()),
            ..HealthReport::ok()
        }
        .with_summary(Some("Replies are slow right now.".to_string()));
        let wire = serde_json::to_vec(&ModuleControlResponse::from(report.clone())).unwrap();
        assert_eq!(
            wire,
            br#"{"op":"health.check","status":"degraded","detail":"queue 3","summary":"Replies are slow right now."}"#
        );
        let decoded = serde_json::from_slice::<ModuleControlResponse>(&wire).unwrap();
        assert_eq!(decoded.health_report(), Some(report));
    }

    #[test]
    fn health_check_reply_decoder_ignores_fields_it_does_not_know() {
        // A newer module may add fields to its health answer. The daemon must
        // keep counting the answer rather than refuse it as malformed.
        let wire = br#"{"op":"health.check","status":"ok","summary":"Fine.","future":{"x":1}}"#;
        let report = serde_json::from_slice::<ModuleControlResponse>(wire)
            .unwrap()
            .health_report()
            .unwrap();
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(report.summary.as_deref(), Some("Fine."));
    }

    #[test]
    fn health_answer_without_causes_keeps_legacy_bytes() {
        let legacy = br#"{"op":"health.check","status":"degraded","detail":"queue 3","metrics":{"queued":3},"summary":"Replies are slow."}"#;
        let old = serde_json::from_slice::<ModuleControlResponse>(legacy).unwrap();
        let answer = serde_json::from_slice::<HealthAnswer>(legacy).unwrap();
        assert_eq!(answer.report(), &old.health_report().unwrap());
        assert!(answer.causes().is_none());
        assert_eq!(serde_json::to_vec(&answer).unwrap(), legacy);
        assert_eq!(
            serde_json::to_vec(&HealthAnswer::from(old.health_report().unwrap())).unwrap(),
            legacy
        );
    }

    #[test]
    fn health_answer_decodes_leniently_and_legacy_reader_ignores_causes() {
        let wire = br#"{"op":"health.check","status":"degraded","summary":"Replies are slow.","causes":[null,{"code":"Not valid","group":"wait"},{"code":"queue_growing","group":"wait","future":true}]}"#;
        let answer: HealthAnswer = serde_json::from_slice(wire).unwrap();
        let causes = answer.causes().unwrap();
        assert_eq!(causes.len(), 1);
        assert_eq!(causes.first().code, "queue_growing");
        let reencoded = serde_json::to_vec(&answer).unwrap();
        let old: ModuleControlResponse = serde_json::from_slice(&reencoded).unwrap();
        assert_eq!(old.health_report().as_ref(), Some(answer.report()));
        for field in ["null", "[]", "{}", "[false]"] {
            let wire = format!(r#"{{"op":"health.check","status":"ok","causes":{field}}}"#);
            assert!(serde_json::from_str::<HealthAnswer>(&wire)
                .unwrap()
                .causes()
                .is_none());
        }
        assert!(
            serde_json::from_str::<HealthAnswer>(r#"{"op":"route.bind","status":"ok"}"#).is_err()
        );
    }
    #[test]
    fn catalog_update_role_declarations_wire_round_trip() {
        for declarations in [
            serde_json::json!({"media-provider/v1": {"engines": ["image"]}}),
            serde_json::json!({}),
        ] {
            let body = serde_json::json!({
                "op": "catalog.update_role_declarations",
                "role_declarations": declarations,
            });
            let request: ModuleControlRequestFromModule =
                serde_json::from_value(body.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), body);
        }
        let body = serde_json::json!({"op": "catalog.update_role_declarations"});
        let response: ModuleControlResponseToModule = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), body);
        assert!(serde_json::from_value::<ModuleControlRequestFromModule>(body).is_err());
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(role, version)| (role.to_string(), version.to_string()))
            .collect()
    }

    #[test]
    fn role_versions_accept_role_names_and_positive_versions() {
        for entries in [
            vec![],
            vec![("tool-provider", "v1")],
            vec![("a", "v9"), ("b2", "v10"), ("x-1-y", "v1203")],
        ] {
            assert_eq!(
                validate_role_versions(&map(&entries)),
                Ok(()),
                "{entries:?}"
            );
        }
        let longest = "a".repeat(MAX_ROLE_NAME_LEN);
        assert_eq!(validate_role_versions(&map(&[(&longest, "v1")])), Ok(()));
        let full: BTreeMap<String, String> = (0..MAX_ROLE_VERSIONS)
            .map(|index| (format!("role-{index}"), "v1".to_string()))
            .collect();
        assert_eq!(validate_role_versions(&full), Ok(()));
    }

    #[test]
    fn role_versions_refuse_malformed_role_names() {
        let too_long = "a".repeat(MAX_ROLE_NAME_LEN + 1);
        for role in [
            "",
            "Tool-provider",
            "tool_provider",
            "tool provider",
            "-tool",
            "tool-",
            "tool--provider",
            "tool.provider",
            "outil-é",
            too_long.as_str(),
        ] {
            let error = validate_role_versions(&map(&[(role, "v1")])).unwrap_err();
            assert_eq!(
                error,
                RoleVersionsError::InvalidRole {
                    role: role.to_string()
                },
                "{role:?}"
            );
            assert_eq!(error.field(), "role_versions");
        }
    }

    #[test]
    fn role_versions_refuse_malformed_versions() {
        for version in [
            "", "v", "v0", "v01", "1", "V1", "v1.0", "v-1", "v1 ", " v1", "vx",
        ] {
            let error = validate_role_versions(&map(&[("tool-provider", version)])).unwrap_err();
            assert_eq!(
                error,
                RoleVersionsError::InvalidVersion {
                    role: "tool-provider".to_string(),
                    version: version.to_string(),
                },
                "{version:?}"
            );
            assert_eq!(error.field(), "role_versions");
        }
    }

    #[test]
    fn role_versions_refuse_more_than_eight_entries() {
        let nine: BTreeMap<String, String> = (0..=MAX_ROLE_VERSIONS)
            .map(|index| (format!("role-{index}"), "v1".to_string()))
            .collect();
        let error = validate_role_versions(&nine).unwrap_err();
        assert_eq!(error, RoleVersionsError::TooMany { count: 9 });
        assert_eq!(error.field(), "role_versions");
        assert!(error.to_string().starts_with("role_versions"), "{error}");
    }

    #[test]
    fn route_bind_omits_absent_role_versions_and_carries_present_ones_verbatim() {
        let bind = |role_versions| ModuleControlRequest::RouteBind {
            route_channel: 1,
            epoch: 1,
            target: crate::RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            identity: crate::BindIdentity::new("h", "s"),
            principal: None,
            consumer_capabilities: None,
            role_versions,
            admission_facts: None,
            scope: None,
            call_mode: None,
        };
        let absent = serde_json::to_value(bind(None)).unwrap();
        assert!(absent.get("role_versions").is_none(), "{absent}");
        let present = bind(Some(map(&[("tool-provider", "v1")])));
        let encoded = serde_json::to_value(&present).unwrap();
        assert_eq!(
            encoded["role_versions"],
            serde_json::json!({ "tool-provider": "v1" })
        );
        let decoded: ModuleControlRequest = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, present);
    }
}

#[cfg(test)]
mod agent_command_tests {
    use super::*;

    #[test]
    fn agent_commands_round_trip_start_finish_and_known_snapshot() {
        let root = AgentCommandRoot {
            pid: 42,
            start_time_ms: 1_700_000_000_123,
        };
        let request = ModuleControlRequestFromModule::AgentCommands {
            started: vec![root],
            finished: vec![AgentCommandFinished {
                pid: 43,
                start_time_ms: root.start_time_ms,
                cpu_ms: Some(100),
            }],
            known: Some(vec![root]),
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"op":"supervisor.agent_commands",
            "started":[{"pid":42,"start_time_ms":1_700_000_000_123_u64}],
            "finished":[{"pid":43,"start_time_ms":1_700_000_000_123_u64,"cpu_ms":100}],
            "known":[{"pid":42,"start_time_ms":1_700_000_000_123_u64}]})
        );
        assert_eq!(
            serde_json::from_value::<ModuleControlRequestFromModule>(value).unwrap(),
            request
        );
        let absent = ModuleControlRequestFromModule::AgentCommands {
            started: Vec::new(),
            finished: vec![AgentCommandFinished {
                pid: 1,
                start_time_ms: 2,
                cpu_ms: None,
            }],
            known: None,
        };
        assert_eq!(
            serde_json::to_value(absent).unwrap(),
            serde_json::json!({"op":"supervisor.agent_commands",
            "started":[],"finished":[{"pid":1,"start_time_ms":2}]})
        );
    }
}
