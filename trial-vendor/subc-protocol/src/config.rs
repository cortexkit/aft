//! Optional module config-gate control bodies.
//!
//! A module opts in by listing [`CONFIG_REVIEW_OP`] in HELLO `control_ops`, not
//! by changing its manifest. Send these operations only after HELLO_ACK advertises
//! [`CONFIG_GATE_CAPABILITY`]. Without it a module keeps its existing file reader;
//! with it, a refusal must never cause a fallback to unapproved files.
//!
//! These standalone bodies leave the existing exhaustive session enums alone.
//! Extension fields are ignored on read. Unknown policy strings preserve their
//! spelling but grant no authority. All calls use channel 0; failures use
//! [`crate::ErrorBody`], not a successful reply with an empty configuration.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{ser::SerializeStruct, Deserialize, Serialize};
use serde_json::Value;
pub use subc_config::{Digest, FieldChange, Layer};

pub const CONFIG_GATE_CAPABILITY: &str = "config.gate";
pub const CONFIG_REVIEW_OP: &str = "config.review";
pub const CONFIG_DECLARE_OP: &str = "config.declare";
pub const CONFIG_GET_OP: &str = "config.get";
pub const CONFIG_APPLIED_OP: &str = "config.applied";
pub const CONFIG_CHANGED_OP: &str = "config.changed";

macro_rules! op_tag {
    ($name:ident, $wire:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        enum $name {
            #[serde(rename = $wire)]
            Op,
        }
    };
}
op_tag!(ReviewOp, "config.review");
op_tag!(DeclareOp, "config.declare");
op_tag!(GetOp, "config.get");
op_tag!(AppliedOp, "config.applied");
op_tag!(ChangedOp, "config.changed");

macro_rules! open_string_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[non_exhaustive]
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(from = "String", into = "String")]
        pub enum $name {
            $($variant,)+
            /// A future spelling, retained for diagnostics but never authority.
            Unknown(String),
        }
        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Unknown(value) => value,
                }
            }
        }
        impl From<String> for $name {
            fn from(value: String) -> Self {
                match value.as_str() {
                    $($wire => Self::$variant,)+
                    _ => Self::Unknown(value),
                }
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> Self { value.as_str().to_owned() }
        }
    };
}
pub(crate) use open_string_enum;

open_string_enum! {
    /// Settings layer identity on the wire. An unknown layer does not define merge precedence.
    ConfigLayer {
        Default => "default", Fleet => "fleet", User => "user", Workspace => "workspace",
        Project => "project"
    }
}
impl ConfigLayer {
    pub fn known_layer(&self) -> Option<Layer> {
        match self {
            Self::Default => Some(Layer::Default),
            Self::Fleet => Some(Layer::Fleet),
            Self::User => Some(Layer::User),
            Self::Workspace => Some(Layer::Workspace),
            Self::Project => Some(Layer::Project),
            Self::Unknown(_) => None,
        }
    }

    fn from_known(layer: Layer) -> Self {
        match layer {
            Layer::Default => Self::Default,
            Layer::Fleet => Self::Fleet,
            Layer::User => Self::User,
            Layer::Workspace => Self::Workspace,
            Layer::Project => Self::Project,
            // A newer subc-config can add a layer before this decoder knows its name.
            _ => serde_json::from_value(serde_json::to_value(layer).expect("serialize Layer"))
                .expect("Layer serializes as a string"),
        }
    }
}

open_string_enum! {
    /// Delivery status. An unknown status must not be treated as an active view.
    ConfigStatus {
        Unstamped => "unstamped", Pending => "pending", Active => "active",
        Failed => "failed", Gated => "gated"
    }
}
impl ConfigStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }
}

open_string_enum! {
    /// Only an explicit ACK acknowledges a complete generation, including readiness.
    ConfigApplyResult { Ack => "ack", Nack => "nack" }
}
impl ConfigApplyResult {
    /// Unknown results have the same fail-closed disposition as a NACK.
    pub fn is_ack(&self) -> bool {
        matches!(self, Self::Ack)
    }
}

/// Immutable raw input, never an instruction to open a mutable path.
///
/// Exactly one of `path` and `proposal_id` identifies the input; the daemon
/// validates that location against the approved declaration. A `fleet` layer
/// has neither: its bytes are the fleet settings document the daemon
/// assembled from verified fleet records. `bytes` and `digest`
/// are either both present or both absent (a missing file, not an empty file).
/// Bytes serialize as canonical RFC 4648 padded base64. Decoding checks both the
/// encoding and the SHA-256 of the exact bytes, including BOMs and line endings.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SnapshotWire")]
pub struct ConfigLayerSnapshot {
    pub module_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub layer: ConfigLayer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
    #[serde(
        serialize_with = "serialize_bytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub bytes: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
}

impl ConfigLayerSnapshot {
    /// Snapshot a file or its absence. An empty byte slice is a present file.
    pub fn file(
        module_id: impl Into<String>,
        layer: ConfigLayer,
        path: impl Into<String>,
        bytes: Option<Vec<u8>>,
    ) -> Self {
        let digest = bytes.as_deref().map(subc_config::raw_digest);
        Self {
            module_id: module_id.into(),
            project_id: None,
            workspace_id: None,
            layer,
            path: Some(path.into()),
            proposal_id: None,
            bytes,
            digest,
        }
    }
}

fn serialize_bytes<S: serde::Serializer>(
    bytes: &Option<Vec<u8>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    bytes
        .as_ref()
        .map(|bytes| STANDARD.encode(bytes))
        .serialize(serializer)
}

#[derive(Deserialize)]
struct SnapshotWire {
    module_id: String,
    project_id: Option<String>,
    workspace_id: Option<String>,
    layer: ConfigLayer,
    path: Option<String>,
    proposal_id: Option<String>,
    bytes: Option<String>,
    digest: Option<Digest>,
}

impl TryFrom<SnapshotWire> for ConfigLayerSnapshot {
    type Error = String;
    fn try_from(wire: SnapshotWire) -> Result<Self, Self::Error> {
        let bytes = wire
            .bytes
            .map(|encoded| {
                let bytes = STANDARD
                    .decode(&encoded)
                    .map_err(|_| "bytes: invalid canonical base64")?;
                if STANDARD.encode(&bytes) != encoded {
                    return Err("bytes: non-canonical base64");
                }
                Ok(bytes)
            })
            .transpose()
            .map_err(str::to_owned)?;
        match (&bytes, &wire.digest) {
            (Some(bytes), Some(digest)) if subc_config::raw_digest(bytes) != *digest => {
                return Err("digest: does not match bytes".into())
            }
            (Some(_), None) => return Err("digest: required with bytes".into()),
            (None, Some(_)) => return Err("bytes: required with digest".into()),
            _ => {}
        }
        Ok(Self {
            module_id: wire.module_id,
            project_id: wire.project_id,
            workspace_id: wire.workspace_id,
            layer: wire.layer,
            path: wire.path,
            proposal_id: wire.proposal_id,
            bytes,
            digest: wire.digest,
        })
    }
}

/// Values of [`ConfigLeftOut::code`]. More can follow; a reader that doesn't
/// know one shows the row's sentence.
pub mod left_out_codes {
    /// This version of the module doesn't have the setting.
    pub const UNKNOWN: &str = "unknown";
    /// The value has another type or shape, or isn't one of the allowed ones.
    pub const INVALID: &str = "invalid";
    /// The setting exists, but a project's file can't set it.
    pub const NOT_ALLOWED: &str = "not_allowed";
    /// The line was approved with the file before this version of the module
    /// knew the setting, so nobody has decided about it yet.
    pub const WAITING: &str = "waiting";
}

/// A piece of a project's settings file that this computer doesn't use. The
/// rest of the file counts.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigLeftOut {
    /// JSON pointer into the file: a setting, or a whole group.
    pub path: String,
    pub layer: ConfigLayer,
    pub code: String,
    /// The piece holds a limit that the project expects and that doesn't
    /// count here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warning: bool,
    /// A finished sentence for a person.
    pub message: String,
}
impl ConfigLeftOut {
    pub fn new(
        path: impl Into<String>,
        layer: ConfigLayer,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            layer,
            code: code.into(),
            warning: false,
            message: message.into(),
        }
    }
}

/// One immutable module/project view. Generation zero with `unstamped` status
/// represents current files before stamping, not an approved generation.
/// Unknown statuses or snapshot layers must not be activated.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigView {
    /// Set only by clients from the config.get reply; never sent by the daemon
    /// in a view. Delivery state, not part of the approved configuration.
    pub declaration_pending: Option<ConfigDeclarationPending>,
    pub generation: u64,
    pub attempt: Option<u64>,
    pub project_id: Option<String>,
    pub effective: Value,
    /// JSON pointer to the known source layer of each effective field. A missing
    /// entry can mean the layer is not known to this version; see [`Self::source_layers`].
    pub sources: BTreeMap<String, Layer>,
    pub layers: Vec<ConfigLayerSnapshot>,
    pub status: ConfigStatus,
    /// Pieces of the project's file that aren't used. When this or
    /// [`Self::more_left_out`] is present, the project layer's `bytes` are the
    /// file without these pieces, written as JSON, and its `digest` belongs to
    /// those bytes. Don't compare them with the file on disk.
    pub left_out: Vec<ConfigLeftOut>,
    /// How many more pieces aren't used than `left_out` names.
    pub more_left_out: Option<u64>,
    unknown_sources: BTreeMap<String, ConfigLayer>,
}
impl ConfigView {
    pub fn new(
        generation: u64,
        effective: Value,
        sources: BTreeMap<String, Layer>,
        layers: Vec<ConfigLayerSnapshot>,
        status: ConfigStatus,
    ) -> Self {
        Self {
            generation,
            declaration_pending: None,
            attempt: None,
            project_id: None,
            effective,
            sources,
            layers,
            status,
            left_out: Vec::new(),
            more_left_out: None,
            unknown_sources: BTreeMap::new(),
        }
    }

    /// All source layers, including names this version does not know. A known
    /// entry in [`Self::sources`] takes precedence over a retained unknown entry.
    pub fn source_layers(&self) -> impl Iterator<Item = (&str, ConfigLayer)> + '_ {
        self.sources
            .iter()
            .map(|(pointer, &layer)| (pointer.as_str(), ConfigLayer::from_known(layer)))
            .chain(
                self.unknown_sources
                    .iter()
                    .filter(|(pointer, _)| !self.sources.contains_key(*pointer))
                    .map(|(pointer, layer)| (pointer.as_str(), layer.clone())),
            )
    }
}

impl Serialize for ConfigView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let fields = 5
            + usize::from(self.attempt.is_some())
            + usize::from(self.project_id.is_some())
            + usize::from(!self.left_out.is_empty())
            + usize::from(self.more_left_out.is_some());
        let mut wire = serializer.serialize_struct("ConfigView", fields)?;
        wire.serialize_field("generation", &self.generation)?;
        if let Some(attempt) = self.attempt {
            wire.serialize_field("attempt", &attempt)?;
        }
        if let Some(project_id) = &self.project_id {
            wire.serialize_field("project_id", project_id)?;
        }
        wire.serialize_field("effective", &self.effective)?;
        wire.serialize_field("sources", &self.source_layers().collect::<BTreeMap<_, _>>())?;
        wire.serialize_field("layers", &self.layers)?;
        wire.serialize_field("status", &self.status)?;
        if !self.left_out.is_empty() {
            wire.serialize_field("left_out", &self.left_out)?;
        }
        if let Some(more) = self.more_left_out {
            wire.serialize_field("more_left_out", &more)?;
        }
        wire.end()
    }
}

impl<'de> Deserialize<'de> for ConfigView {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "ConfigView")]
        struct Wire {
            generation: u64,
            attempt: Option<u64>,
            project_id: Option<String>,
            effective: Value,
            sources: BTreeMap<String, ConfigLayer>,
            layers: Vec<ConfigLayerSnapshot>,
            status: ConfigStatus,
            #[serde(default)]
            left_out: Vec<ConfigLeftOut>,
            #[serde(default)]
            more_left_out: Option<u64>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let mut view = Self::new(
            wire.generation,
            wire.effective,
            BTreeMap::new(),
            wire.layers,
            wire.status,
        );
        view.attempt = wire.attempt;
        view.project_id = wire.project_id;
        view.left_out = wire.left_out;
        view.more_left_out = wire.more_left_out;
        for (pointer, layer) in wire.sources {
            if let Some(known) = layer.known_layer() {
                view.sources.insert(pointer, known);
            } else {
                view.unknown_sources.insert(pointer, layer);
            }
        }
        Ok(view)
    }
}

/// Pure daemon-to-module review of immutable candidate layers against a supplied
/// last-approved base, which the plan replaces and which can differ from the
/// generation the module is running. The module must not read files, environment,
/// network or secrets, or recompute old values under a new build. `base: null`
/// means there is no previous approval.
///
/// Pieces of a project's file that don't fit the declared schema are not in
/// `layers`: the project layer's `bytes` are then the rest of the file, written
/// as JSON, with the digest of those bytes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigReviewRequest {
    op: ReviewOp,
    pub base_generation: u64,
    pub layers: Vec<ConfigLayerSnapshot>,
    pub base: Option<ConfigView>,
}
impl ConfigReviewRequest {
    pub fn new(
        base_generation: u64,
        layers: Vec<ConfigLayerSnapshot>,
        base: Option<ConfigView>,
    ) -> Self {
        Self {
            op: ReviewOp::Op,
            base_generation,
            layers,
            base,
        }
    }
}

/// A field or project refusal. Cross-field reasons name every implicated JSON
/// pointer in `paths`. Reasons must not contain secret values.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigReviewRefusal {
    pub code: String,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub reasons: Vec<String>,
}
impl ConfigReviewRefusal {
    pub fn new(code: impl Into<String>, paths: Vec<String>, reasons: Vec<String>) -> Self {
        Self {
            code: code.into(),
            paths,
            project_id: None,
            reasons,
        }
    }
}

/// The module's verdict on a settings change. Any refusal prevents approval.
///
/// The daemon lists the changed fields itself and, from subc-daemon 0.68.24,
/// ignores `fields`. An older daemon refuses the plan unless `fields` equals its
/// own list: one entry per leaf whose value or source layer changed.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigReviewReply {
    op: ReviewOp,
    pub fields: Vec<FieldChange>,
    pub refusals: Vec<ConfigReviewRefusal>,
}
impl ConfigReviewReply {
    pub fn new(fields: Vec<FieldChange>, refusals: Vec<ConfigReviewRefusal>) -> Self {
        Self {
            op: ReviewOp::Op,
            fields,
            refusals,
        }
    }
}

/// Declare once after HELLO_ACK and before the first get or applied on this
/// connection. The schema and layer locations are proposals, not authority:
/// only the approved declaration is enforced after stamping. Workspace mappings
/// remain daemon-owned. Module identity comes from the connection, never a body.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigDeclareRequest {
    op: DeclareOp,
    pub schema: Value,
    pub user_file: String,
    pub project_dirs: Vec<String>,
}
impl ConfigDeclareRequest {
    pub fn new(schema: Value, user_file: impl Into<String>, project_dirs: Vec<String>) -> Self {
        Self {
            op: DeclareOp::Op,
            schema,
            user_file: user_file.into(),
            project_dirs,
        }
    }
}

/// Pull the caller's view. Exact-generation selectors are only for the caller's
/// daemon-assigned delivery attempt, not arbitrary modules or project tuples.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigGetRequest {
    op: GetOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
}
impl ConfigGetRequest {
    pub fn new() -> Self {
        Self {
            op: GetOp::Op,
            project_id: None,
            generation: None,
            attempt: None,
        }
    }
}
impl Default for ConfigGetRequest {
    fn default() -> Self {
        Self::new()
    }
}

/// Active and optional pending views. Apply `pending` before ACKing it; retain
/// `active` for recovery. A module with no approved configuration is refused
/// with [`crate::error_codes::CONFIG_GATED`], never given empty file bytes.
/// `active: null` is permitted when a first delivery has no prior active view.
/// A changed declaration can receive only the approved active view, with
/// `declaration_pending` on this reply and a catch-up attempt on that view.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigGetReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_pending: Option<ConfigDeclarationPending>,
    op: GetOp,
    pub active: Option<ConfigView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<ConfigView>,
}
impl ConfigGetReply {
    pub fn new(active: Option<ConfigView>, pending: Option<ConfigView>) -> Self {
        Self {
            declaration_pending: None,
            op: GetOp::Op,
            active,
            pending,
        }
    }
}

/// A newer declaration awaits approval. An absent digest means no plan carries it yet.
/// Unknown members are ignored for forward compatibility.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDeclarationPending {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_digest: Option<subc_config::Digest>,
}

/// A complete-generation outcome bound to the caller's child, project and
/// delivery attempt. An ACK includes readiness, never a partial field apply.
/// Duplicate, stale or wrong-generation outcomes cannot move active pointers.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigAppliedRequest {
    op: AppliedOp,
    pub generation: u64,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub result: ConfigApplyResult,
    pub reasons: Vec<String>,
}
impl ConfigAppliedRequest {
    pub fn new(
        generation: u64,
        attempt: u64,
        result: ConfigApplyResult,
        reasons: Vec<String>,
    ) -> Self {
        Self {
            op: AppliedOp::Op,
            generation,
            attempt,
            project_id: None,
            result,
            reasons,
        }
    }
}

/// Daemon hint to the active delivery target only. Resynchronize on reconnect
/// and ignore stale hints; this is not an activation record.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigChanged {
    op: ChangedOp,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// JSON pointers of fields whose view changed.
    pub fields: Vec<String>,
}
impl ConfigChanged {
    pub fn new(generation: u64, fields: Vec<String>) -> Self {
        Self {
            op: ChangedOp::Op,
            generation,
            project_id: None,
            fields,
        }
    }
}

macro_rules! empty_reply {
    ($(#[$meta:meta])* $name:ident, $tag:ident) => {
        $(#[$meta])*
        #[non_exhaustive]
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub struct $name { op: $tag }
        impl $name { pub fn new() -> Self { Self { op: $tag::Op } } }
        impl Default for $name { fn default() -> Self { Self::new() } }
    };
}
open_string_enum! {
    /// Scope of a settings view checked against a declaration.
    ConfigViewScope { User => "user", Project => "project" }
}

/// A refusal of a saved settings view, without any setting values or raw bytes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigViewProblem {
    pub scope: ConfigViewScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub code: String,
    /// JSON pointer of the offending setting, when the refusal names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
    /// The validation rule's name, not its schema parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// Absolute path of the saved settings file, when the source is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Plain-text explanation for a refusal that `pointer` and `rule` don't
    /// describe on their own, such as keys written twice in one file. Never
    /// contains setting values. Omitted when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
impl ConfigViewProblem {
    pub fn new(project_id: Option<String>, code: impl Into<String>) -> Self {
        Self {
            scope: if project_id.is_some() {
                ConfigViewScope::Project
            } else {
                ConfigViewScope::User
            },
            project_id,
            code: code.into(),
            pointer: None,
            rule: None,
            file: None,
            detail: None,
        }
    }
}

/// Diagnostic fields shared by declare replies and module Settings rows.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigViewProblems {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub view_problems: Vec<ConfigViewProblem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more_view_problems: Option<u64>,
    /// Some project views could not be checked within the scan budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_scan_incomplete: bool,
}

/// Receipt of a declaration does not approve its schema or locations.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDeclareReply {
    op: DeclareOp,
    #[serde(flatten)]
    pub problems: ConfigViewProblems,
}
impl ConfigDeclareReply {
    pub fn new() -> Self {
        Self {
            op: DeclareOp::Op,
            problems: ConfigViewProblems::default(),
        }
    }
}
impl Default for ConfigDeclareReply {
    fn default() -> Self {
        Self::new()
    }
}
empty_reply! {
    /// Receipt of an outcome; refusals travel in an ERROR frame instead.
    ConfigAppliedReply, AppliedOp
}
