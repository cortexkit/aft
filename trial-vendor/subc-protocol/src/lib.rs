//! subc wire contract.
//!
//! This crate is the single source of truth for the subc <-> module wire,
//! shared by subc-core and AFT. It defines the **envelope** (the fixed
//! 21-byte routing header subc splices on), the canonical subc-generated body
//! schemas such as [`ErrorBody`], and the capability manifest. JSON-RPC request
//! and response bodies remain module-owned opaque payloads to subc.
//!
//! Config-gate bodies expose `subc-config` types in the public API: a breaking
//! `subc-config` release is a breaking `subc-protocol` release.
//!
//! ## The envelope (locked — see docs/subc-core-architecture.md §4.8)
//!
//! ```text
//!  offset  size  field     type    purpose
//!    0      4    len       u32     # of BODY bytes after this 21-byte header
//!    4      1    ver       u8      envelope version
//!    5      1    type      u8      frame kind (see FrameType)
//!    6      1    flags     u8     bit0 BINARY · bits1-2 PRIORITY · bit3 LAST · bits4-5 ADMISSION · bit6 DAEMON_ORIGIN · bit7 SUBSCRIPTION
//!    7      2    channel   u16     route = (component, session); 0 = subc itself
//!    9      4    epoch     u32     per-slot binding epoch; 0 on channel 0
//!   13      8    corr      u64     correlation id; CANCEL carries the target call's corr
//!   21 -> body
//! ```
//!
//! Little-endian (same-machine, native, no byte-swap on the hot path).
//!
//! **Frozen prefix (the versioning invariant):** `len` (u32 @ 0) and `ver`
//! (u8 @ 4) keep fixed meaning + position in *every* future version. A reader
//! of any version can therefore always read the first 5 bytes, learn `ver`,
//! look up that version's header length, read the rest, and splice `len` body
//! bytes. `decode_header` enforces this discipline.

#![forbid(unsafe_code)]

use std::{error::Error, fmt};

use serde::{Deserialize, Serialize};

pub use machine_id::{MachineId, MachineIdError};

pub mod approver;
pub mod call_mode;
pub mod claim;
pub mod config;
pub mod consent;
pub mod fleet_settings;
pub mod frame;
pub mod framed_body;
pub mod hooks;
pub mod machine_id;
pub mod manifest;
pub mod module_id;
pub mod operator_review;
pub mod peer;
pub mod policy_root;
pub mod provider_declarations;
pub mod restore;
pub mod scope;
pub mod session;
pub mod tool_call;

#[cfg(test)]
mod reader_skew;

/// Canonical error codes emitted by subc.
///
/// Error frames remain extensible strings; daemon-owned refusals need identical
/// spelling and operation-specific retry policies across the daemon and SDKs.
pub mod error_codes {
    pub const CATALOG_UPDATE_FROZEN_CAPABILITY: &str = "catalog_update_frozen_capability";
    use crate::Flags;

    /// No approved configuration is available. Keep the last view, never fall
    /// back to files or exit merely because this refusal was received.
    pub const CONFIG_GATED: &str = "config_gated";
    /// A saved plan's read set changed. The refusal carries no fresh digest.
    pub const PLAN_STALE: &str = "plan_stale";
    pub const LAYER_FORBIDDEN: &str = "layer_forbidden";
    pub const BOUND_VIOLATED: &str = "bound_violated";
    pub const VALUE_INVALID: &str = "value_invalid";
    pub const CREDENTIAL_SHARED: &str = "credential_shared";
    pub const LAYER_SYMLINK: &str = "layer_symlink";
    pub const LAYER_NOT_REGULAR: &str = "layer_not_regular";
    pub const LAYER_HARDLINKED: &str = "layer_hardlinked";
    pub const LAYER_TOO_LARGE: &str = "layer_too_large";
    pub const LAYER_ROOT_INVALID: &str = "layer_root_invalid";
    pub const LAYER_ROOT_AMBIGUOUS: &str = "layer_root_ambiguous";
    pub const EDIT_SPANS_FILES: &str = "edit_spans_files";
    pub const PROJECT_APPLY_KIND_UNSUPPORTED: &str = "project_apply_kind_unsupported";
    pub const CREDENTIAL_LAYER_UNSUPPORTED: &str = "credential_layer_unsupported";
    pub const UNKNOWN_WORKSPACE: &str = "unknown_workspace";
    pub const WORKSPACE_MISMATCH: &str = "workspace_mismatch";
    pub const UNKNOWN_PROJECT: &str = "unknown_project";
    /// Declare exactly once per connection, before config.get or config.applied.
    pub const DECLARATION_ORDER: &str = "declaration_order";
    pub const PROGRAM_REFUSED: &str = "program_refused";
    pub const STORE_TAMPERED: &str = "store_tampered";
    /// The store write is durable, but the protected revision-and-digest record
    /// that detects replay has not caught up. Keep the current view and report
    /// config.applied again after that protected record can be updated.
    pub const ANCHOR_PENDING: &str = "anchor_pending";
    pub const GENERATION_PRUNED: &str = "generation_pruned";
    /// Nobody can answer yet, for example because no phone is paired.
    pub const APPROVAL_SURFACE_UNAVAILABLE: &str = "approval_surface_unavailable";
    /// The plan doesn't fit on an approval card. The same plan never will, so it
    /// needs a review on the computer itself.
    pub const APPROVAL_PLAN_TOO_LARGE: &str = "approval_plan_too_large";
    /// The operator declined, or the desktop app, phone card or OS prompt did
    /// not answer in time.
    pub const APPROVAL_DECLINED: &str = "approval_declined";
    /// The connection is not the module's delivery target. This refusal never
    /// sets the module to gated and never changes its delivery state.
    pub const NOT_DELIVERY_TARGET: &str = "not_delivery_target";

    /// Minting is allowed only on the spawn's live primary registration channel,
    /// never on a claim-bound connection. TERMINAL.
    pub const CLAIM_MINT_NOT_ALLOWED: &str = "claim_mint_not_allowed";
    /// The spawn has 64 unredeemed claims after reclaiming expired claims.
    /// RETRYABLE once claims are consumed or expire.
    pub const CLAIM_UNREDEEMED_LIMIT: &str = "claim_unredeemed_limit";
    /// The spawn has exhausted its claim-minting rate limit. RETRYABLE; `ErrorBody.detail`
    /// carries `retry_after_ms`, the backoff in milliseconds.
    pub const CLAIM_RATE_LIMITED: &str = "claim_rate_limited";
    /// The spawn has 256 live claim-bound connections. RETRYABLE after closing
    /// a connection; the refused presentation's connection is always closed.
    pub const CLAIM_CONNECTION_LIMIT: &str = "claim_connection_limit";
    /// An unknown, reused, expired or revoked claim. TERMINAL and deliberately
    /// indistinguishable: the refusal never reveals which condition applied.
    pub const CLAIM_INVALID: &str = "claim_invalid";
    /// Presentation was not the connection's first frame after handshake.
    /// TERMINAL; the refused connection is closed, never left direct.
    pub const CLAIM_PRESENT_NOT_FIRST: &str = "claim_present_not_first";
    /// A prefix claim's module id was refused, or the minting module does not
    /// own its longest matching reserved prefix. TERMINAL.
    pub const CLAIM_PREFIX_REFUSED: &str = "claim_prefix_refused";

    /// A resume HELLO was refused. The module must stop rather than retry.
    pub const RESUME_REFUSED: &str = "resume_refused";
    /// The local endpoint does not yet accept module HELLOs.
    pub const LOCAL_ENDPOINT_CLIENTS_ONLY: &str = "local_endpoint_clients_only";

    /// Retry only a refusal from a local listener that is not serving resume.
    /// Other HELLO refusals, including unknown codes, are terminal. Connection
    /// and handshake failures are not HELLO refusals and are classified separately.
    pub fn is_retryable_resume_hello(code: &str) -> bool {
        code == LOCAL_ENDPOINT_CLIENTS_ONLY
    }

    /// Retry classification for `claim.mint` and `claim.present` refusals.
    /// Unknown codes are terminal. Every refused presentation closes its
    /// connection, including retryable refusals; retry on a new connection,
    /// never by continuing as a direct caller.
    pub fn is_retryable_claim(code: &str) -> bool {
        matches!(
            code,
            CLAIM_UNREDEEMED_LIMIT | CLAIM_RATE_LIMITED | CLAIM_CONNECTION_LIMIT
        )
    }

    /// Whether an agent declaration may be retried with a fresh correlation
    /// and, for a closed declaration queue, a current supervised connection.
    pub fn is_retryable_agent_commands(code: &str) -> bool {
        matches!(
            code,
            AGENT_ROOTS_FULL | DECLARATION_CLOSED | DUPLICATE_CORRELATION | "busy"
        )
    }

    /// RETRYABLE after live command capacity is available; accepted batch peers remain committed.
    pub const AGENT_ROOTS_FULL: &str = "agent_roots_full";
    /// RETRYABLE on a current supervised connection, not on the closed declaration queue.
    pub const DECLARATION_CLOSED: &str = "declaration_closed";
    /// RETRYABLE with a fresh correlation; the original declaration remains in flight.
    pub const DUPLICATE_CORRELATION: &str = "duplicate_correlation";

    pub const UNKNOWN_CHANNEL: &str = "unknown_channel";
    pub const STALE_ROUTE_EPOCH: &str = "stale_route_epoch";
    /// A caller or target authority epoch changed before the bind committed.
    /// Retry the open to capture current authority. This refusal never
    /// closes the shared module connection and does not prove non-delivery.
    pub const STALE_AUTHORITY_EPOCH: &str = "stale_authority_epoch";
    /// HELLO carried malformed or oversized provider declarations.
    pub const INVALID_PROVIDER_DECLARATIONS: &str = "invalid_provider_declarations";
    /// A catalog update tried to change declarations fixed for the spawn.
    pub const CATALOG_UPDATE_FROZEN_DECLARATIONS: &str = "catalog_update_frozen_declarations";
    /// An opted-in established route has no free request or watch credit.
    /// The daemon did not forward this request; retry on the same route, never
    /// by treating the route as dead or reopening it.
    pub const ROUTE_BUSY: &str = "route_busy";
    /// A module reply exceeds the client connection's whole egress byte budget.
    /// TERMINAL for this request: the module already received it, and retrying
    /// unchanged would produce the same oversized reply. The route stays open.
    pub const FRAME_TOO_LARGE: &str = "frame_too_large";
    pub const UNKNOWN_MODULE: &str = "unknown_module";
    pub const MODULE_REMOVED: &str = "module_removed";
    /// The target module's endpoint is draining for a reload, restart or disable.
    ///
    /// On the data plane (an `ERROR` frame answering a `REQUEST` on a bound route)
    /// this code is a PRE-SEND GUARANTEE: the daemon returns it only when the
    /// request could not take a route credit because the endpoint is draining,
    /// and it returns it BEFORE forwarding, so the module never received the
    /// request. A caller may therefore re-dispatch the same request once the
    /// route is reopened without risking a duplicated side effect, exactly as it
    /// may after `unknown_channel`. The daemon keeps this guarantee:
    /// `supervisor_reload_rejects_new_work_during_drain` asserts the module's
    /// event journal never records the rejected request. A request the module
    /// already received is answered by the module (or its route closes with
    /// `route.closed`), never by this code.
    pub const MODULE_RELOADING: &str = "module_reloading";
    pub const MODULE_WARMING: &str = "module_warming";
    pub const TARGET_UNAVAILABLE: &str = "target_unavailable";
    /// `route.open` resolved a target that does not match `expect_target`.
    /// No bind was sent. The caller must refresh the catalog before choosing a new pin.
    pub const TARGET_CHANGED: &str = "target_changed";
    /// A flow-scoped route targets a module that does not provide
    /// either `flow-scopes/v1` or `call-modes/v1`. TERMINAL: decoding `flow_id`
    /// alone does not promise flow behaviour, and removing it would silently
    /// change the identity.
    pub const TARGET_FLOW_UNSUPPORTED: &str = "target_flow_unsupported";
    /// The target cannot safely receive a federated flow or run claim.
    pub const TARGET_FEDERATED_UNSUPPORTED: &str = "target_federated_unsupported";
    /// A describe reader has not declared the federated provider contract.
    pub const SCOPE_FEDERATED_UNSUPPORTED: &str = "scope_federated_unsupported";
    /// Federated facts cannot change within a scope epoch.
    pub const SCOPE_FEDERATED_CHANGED: &str = "scope_federated_changed";
    /// The target cannot interpret a personal scope stamp safely.
    pub const TARGET_PERSONAL_UNSUPPORTED: &str = "target_personal_unsupported";
    /// The reader did not declare support for personal scopes.
    pub const SCOPE_PERSONAL_UNSUPPORTED: &str = "scope_personal_unsupported";
    /// The owner tried to add or remove the personal mark in a live epoch.
    pub const SCOPE_PERSONAL_CHANGED: &str = "scope_personal_changed";
    /// An agent-run-scoped route targets a module providing neither
    /// `agent-run-scopes/v1` nor `call-modes/v1`, or a delegating run targets a
    /// module without `call-modes/v1`. TERMINAL: removing `run_id` or delegation
    /// would silently change the identity or authority under which the route acts.
    pub const TARGET_AGENT_RUN_UNSUPPORTED: &str = "target_agent_run_unsupported";
    pub const MODULE_TIMEOUT: &str = "module_timeout";
    /// The target module is declared as speaking no subc wire protocol
    /// (`protocol: "none"` in daemon config), so it has no control lane and can
    /// never accept a route. The daemon supervises its process and nothing else.
    ///
    /// TERMINAL, and deliberately neither of its two neighbours. It is not
    /// `unknown_module`, which means "no module of this id is registered or
    /// supervised here" and is likewise terminal; retrying here would storm the
    /// daemon forever, because the answer is a property of the module's
    /// declaration rather than of its current state. It is not `module_removed` either: the module is configured,
    /// running, and supervised. Only an edit to its configuration can change
    /// this answer, and a caller cannot wait that out.
    pub const MODULE_NO_PROTOCOL: &str = "module_no_protocol";
    /// A request field is malformed. The error's `detail.field` names the field
    /// (for a `route.open`, `role_versions`). TERMINAL: the same request will be
    /// refused the same way every time, so only a corrected request can succeed.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// The caller identifies as Alfonso Desktop on macOS, but the daemon
    /// does not trust this build. TERMINAL for this connection.
    pub const OPERATOR_CARRIER_REQUIRED: &str = "operator_carrier_required";
    /// The daemon could not finish verifying an Alfonso Desktop build.
    /// Nothing was sent to the target; RETRYABLE within the caller's deadline.
    pub const OPERATOR_VERIFICATION_UNAVAILABLE: &str = "operator_verification_unavailable";

    /// A `route.open` named a scope whose owner is configured but has not
    /// synced since this daemon incarnation started. RETRYABLE: after a daemon
    /// restart a carrier's open can arrive before the owner re-syncs, and the
    /// carrier waits within its own deadline. See `docs/designs/daemon-scopes.md`.
    pub const SCOPE_NOT_SYNCED: &str = "scope_not_synced";
    /// A scoped `route.open` was admitted, but the scope record changed before
    /// the module's bind committed. Nothing was sent on the route, so the caller
    /// may re-open against the current record: RETRYABLE.
    pub const SCOPE_CHANGED: &str = "scope_changed";
    /// A target module refused the bind because it can't yet resolve where
    /// the session's state lives, for example while it repairs its session
    /// index after a first start or a rollback. The target answers this from
    /// its own bind, so the daemon relays it unchanged. Nothing was sent on
    /// the route, so the caller may re-open within its deadline: RETRYABLE.
    pub const SESSION_ADDRESS_UNAVAILABLE: &str = "session_address_unavailable";
    /// A target module refused the bind because the state this route would
    /// work on, such as the project folder it resolved for the route, is
    /// temporarily in use: a read or write still running on it, or its setup
    /// not finished. Unlike `session_address_unavailable`, the module knows
    /// where that state is; something running blocks it. The module answers
    /// this from its own bind and the daemon relays it unchanged. Nothing was
    /// sent on the route, so the caller may re-open within its own deadline:
    /// RETRYABLE.
    ///
    /// Optional `detail` fields, which a caller must not rely on:
    /// `reason`, a short cause such as `reader`, and `retry_after_ms`, the
    /// module's estimate of when to try again, which a caller never waits
    /// past its own deadline. A module sends this code only once its callers
    /// run SDKs that classify it as retryable (subc-protocol 0.34.3 or
    /// `@cortexkit/subc-client` 0.23.1 and later); nothing enforces that, and
    /// an older caller ends the open as if refused for good.
    pub const BIND_BUSY: &str = "bind_busy";
    /// A scoped `route.open` named no `scope_epoch`. Every opener names one,
    /// the owner included, so an old call can never be carried into a newer
    /// session that reused the ref. TERMINAL.
    pub const SCOPE_EPOCH_REQUIRED: &str = "scope_epoch_required";
    /// A scoped `route.open` named a ref the owner's synced set does not hold,
    /// or an owner that is not a configured module. TERMINAL.
    pub const SCOPE_NOT_LIVE: &str = "scope_not_live";
    /// A scoped `route.open` named a `scope_epoch` that is not the live one, or
    /// the scope ended between admission and commit. TERMINAL.
    pub const SCOPE_ENDED: &str = "scope_ended";
    /// The opener of a scoped `route.open` is neither the scope's owner nor a
    /// listed carrier, or it is a targeted carrier and the target module is not
    /// in its list. TERMINAL.
    pub const SCOPE_NOT_CARRIER: &str = "scope_not_carrier";
    /// A scope with a bind-proof hash requires every opener, including its
    /// owner, to present the proof. TERMINAL.
    pub const SCOPE_BIND_PROOF_REQUIRED: &str = "scope_bind_proof_required";
    /// The proof is malformed or does not match the scope's hash. TERMINAL.
    pub const SCOPE_BIND_PROOF_MISMATCH: &str = "scope_bind_proof_mismatch";
    /// An idle-only epoch/proof replacement found routes, admitted binds or
    /// connected presence under the live epoch. Per-record refusal. TERMINAL.
    pub const SCOPE_EPOCH_IN_USE: &str = "scope_epoch_in_use";
    /// Raised by a carrier, never by the daemon: the daemon does not advertise
    /// `scopes/v1`, so the carrier fails the call instead of opening an
    /// unscoped route.
    pub const SCOPE_UNSUPPORTED: &str = "scope_unsupported";

    /// `scope.sync` or `scope.apply` came from a connection that is not the
    /// owner's sync authority: another connection of the same launch holds it,
    /// or this connection's launch is no longer the owner's current one (a
    /// blue/green swap candidate before cutover, or an incumbent after it).
    pub const SCOPE_SYNC_NOT_AUTHORITY: &str = "scope_sync_not_authority";
    /// `scope.apply` came from a connection that has not taken sync authority
    /// through an accepted full `scope.sync`. The whole call changes nothing.
    pub const SCOPE_SYNC_REQUIRED: &str = "scope_sync_required";
    /// `scope.sync` or `scope.apply` carried a generation no larger than the last
    /// one the authority accepted. The whole call is refused and nothing changes.
    pub const SCOPE_SYNC_STALE: &str = "scope_sync_stale";
    /// `scope.sync` or `scope.apply` exceeds the owner's live-scope limit.
    /// The whole call is refused and nothing changes.
    pub const SCOPE_LIVE_LIMIT_EXCEEDED: &str = "scope_live_limit_exceeded";
    /// One record in a `scope.sync` or `scope.apply` carried more attribute bytes
    /// than a scope may hold. The whole call is refused and nothing changes.
    pub const SCOPE_ATTRIBUTES_TOO_LARGE: &str = "scope_attributes_too_large";

    // Per-record refusals: each is reported against one record in the
    // `scope.sync` or `scope.apply` reply. A refusal itself does not change the
    // ref or undo expiry processing; other records in the call still apply.

    /// The record lowers the `scope_epoch` the daemon holds for its ref.
    pub const SCOPE_EPOCH_REGRESSED: &str = "scope_epoch_regressed";
    /// The record names an `(owner, ref, scope_epoch)` that already ended in
    /// this daemon incarnation; an ended session cannot come back.
    pub const SCOPE_EPOCH_ENDED: &str = "scope_epoch_ended";
    /// The record's deadline has passed, or this ref at this epoch was ended by
    /// expiry and its tombstone is still held. The same session epoch cannot
    /// return.
    pub const SCOPE_EXPIRED: &str = "scope_expired";
    /// The record adds, removes or changes the deadline of a live scope at the
    /// same epoch. A different deadline requires a new session epoch.
    pub const SCOPE_EXPIRY_IMMUTABLE: &str = "scope_expiry_immutable";
    /// The record's deadline is more than `scope::MAX_SCOPE_EXPIRY_AHEAD_MS`
    /// ahead of the daemon's current Unix wall clock.
    pub const SCOPE_EXPIRY_TOO_FAR: &str = "scope_expiry_too_far";
    /// The record changes `kind` at the same `scope_epoch`.
    pub const SCOPE_KIND_CHANGED: &str = "scope_kind_changed";
    pub const INVALID_WORKDIR: &str = "invalid_workdir";
    pub const SCOPE_WORKDIR_CHANGED: &str = "scope_workdir_changed";
    /// Installed flow identity cannot be added, changed or removed within an epoch.
    pub const SCOPE_FLOW_IDENTITY_CHANGED: &str = "scope_flow_identity_changed";
    pub const SCOPE_PROJECT_CHANGED: &str = "scope_project_changed";
    /// The record would change billing mode or identity under a retained ref.
    pub const SCOPE_BILLING_IDENTITY_CHANGED: &str = "scope_billing_identity_changed";
    /// A scope billed to its parent is waiting for its parent link to settle.
    pub const SCOPE_PARENT_PENDING: &str = "scope_parent_pending";
    /// The parent link of a scope billed to its parent has ended.
    pub const SCOPE_PARENT_ENDED: &str = "scope_parent_ended";
    /// The record sets authority-controlled attributes and its owner is not
    /// listed in `scope_authority_owners`, or combines `on_behalf_of_agent` with
    /// `agent_id`, `delegates`, `flow_id` or `run_id`, or supplies an incomplete
    /// installed flow identity or one without `flow_id`.
    pub const SCOPE_ATTRIBUTE_NOT_PERMITTED: &str = "scope_attribute_not_permitted";
    /// The record's parent link is not permitted: the parent's owner has synced
    /// and the parent is not live at the named epoch, the syncing owner is
    /// neither the parent's owner nor in its `child_owners`, or the link would
    /// close a cycle.
    pub const SCOPE_PARENT_NOT_PERMITTED: &str = "scope_parent_not_permitted";
    /// A targeted carrier entry lists no target modules, or more than
    /// `scope::MAX_CARRIER_TARGETS`.
    pub const SCOPE_CARRIER_TARGETS_INVALID: &str = "scope_carrier_targets_invalid";
    /// The record sets `delegates` without an `agent_id` to delegate.
    pub const SCOPE_DELEGATES_WITHOUT_AGENT: &str = "scope_delegates_without_agent";
    /// The record sets `run_id` without either `agent_id` (an agent run) or
    /// `on_behalf_of_agent` (a worker run).
    pub const SCOPE_RUN_ID_WITHOUT_AGENT: &str = "scope_run_id_without_agent";
    /// The record sets both `run_id` and `flow_id`; a run scope is not a flow scope.
    pub const SCOPE_RUN_ID_WITH_FLOW_ID: &str = "scope_run_id_with_flow_id";
    /// Legacy refusal for a record setting `run_id` with `delegates`.
    /// No longer emitted by validation: run records may delegate, and route
    /// admission instead requires a target providing `call-modes/v1`.
    pub const SCOPE_RUN_ID_DELEGATES: &str = "scope_run_id_delegates";

    /// An `operator.confirm` was declined or withdrawn. `detail.reason` is
    /// `person`, `backoff`, `route_closed`, `module_closed` or `caller_cancelled`.
    pub const OPERATOR_DECLINED: &str = "operator_declined";
    /// An `operator.confirm` was not allowed to prompt or could not complete.
    /// `detail.reason` is `no_presence`, `timeout`, `module_limit`, `queue_full`, `queue_wait`,
    /// `provider_stuck`, `unsupported_platform`, `provider_error` or `app_only`.
    /// `app_only` means the request requires a trusted app or phone route.
    pub const OPERATOR_PRESENCE_UNAVAILABLE: &str = "operator_presence_unavailable";
    /// The summary of an `operator.confirm` breaks the daemon's summary rules.
    pub const OPERATOR_SUMMARY_INVALID: &str = "operator_summary_invalid";
    pub const OPERATOR_REVIEW_INVALID: &str = "operator_review_invalid";
    /// An `operator.confirm` is not from a nonce-proven module connection for
    /// an open route with a verified opener on that connection.
    pub const OPERATOR_REQUEST_NOT_PERMITTED: &str = "operator_request_not_permitted";

    /// Whether a `route.open` refusal code permits retrying in place within the
    /// caller's deadline. If the body is available, use
    /// [`is_retryable_route_open_refusal`] to honor the daemon's recovery verdict.
    ///
    /// This lives beside the codes because every consumer with its own
    /// connection layer needs the same answer: a copied list breaks loudly on
    /// a renamed code and silently on an added one. The SDKs call this; the
    /// golden `decision_tables.json` (`route_open_retryable`) is the record
    /// the daemon and every SDK are tested against, and the test in
    /// `golden_json.rs` holds this function to it.
    ///
    /// Unknown codes are terminal: a refusal this crate has never heard of
    /// must not be retried on the strength of a match-all arm.
    ///
    /// `unknown_module` is terminal: it now means only "no module of this id
    /// is registered or supervised here" — a typo, or a peer not deployed on
    /// this host. The daemon reports a configured-but-late target with its own
    /// retryable codes (`module_warming`, `target_unavailable`), so a caller
    /// that races an unsupervised module's HELLO owns its own retry; retrying
    /// in place only papers over that race for one narrow window.
    pub fn is_retryable_route_open(code: &str) -> bool {
        if matches!(
            code,
            OPERATOR_CARRIER_REQUIRED
                | TARGET_FLOW_UNSUPPORTED
                | FEDERATED_STAMP_REQUIRED
                | TARGET_FEDERATED_UNSUPPORTED
                | TARGET_PERSONAL_UNSUPPORTED
                | SCOPE_PERSONAL_UNSUPPORTED
                | SCOPE_PERSONAL_CHANGED
                | TARGET_AGENT_RUN_UNSUPPORTED
                | SCOPE_BIND_PROOF_REQUIRED
                | SCOPE_BIND_PROOF_MISMATCH
                | SCOPE_EPOCH_IN_USE
                | TARGET_CHANGED
        ) {
            return false;
        }
        matches!(
            code,
            MODULE_RELOADING
                | MODULE_WARMING
                | TARGET_UNAVAILABLE
                | MODULE_TIMEOUT
                | SCOPE_NOT_SYNCED
                | SCOPE_PARENT_PENDING
                | SCOPE_CHANGED
                | SESSION_ADDRESS_UNAVAILABLE
                | BIND_BUSY
                | OPERATOR_VERIFICATION_UNAVAILABLE
                | STALE_AUTHORITY_EPOCH
        )
    }

    /// Whether a `route.open` refusal can be retried in place. An explicit
    /// `detail.expected_back: false` means waiting will not bring the target back.
    pub fn is_retryable_route_open_refusal(error: &crate::ErrorBody) -> bool {
        is_retryable_route_open(&error.code)
            && error
                .detail
                .as_ref()
                .and_then(|detail| detail.get("expected_back"))
                .and_then(serde_json::Value::as_bool)
                != Some(false)
    }

    /// The scope requires a federated stamp, but the target cannot read one.
    pub const FEDERATED_STAMP_REQUIRED: &str = "federated_stamp_required";
    /// Only the configured federated owner with route-authorize/v1 may ask.
    pub const ROUTE_AUTHORIZE_NOT_PERMITTED: &str = "route_authorize_not_permitted";

    /// Whether the caller should evict this established route, reopen it, and
    /// resend the request once. Consumers mapping route death to their own
    /// custody, provider, or suspect verdict keep their own named code lists;
    /// sharing this predicate for those meanings can change a verdict on a
    /// protocol bump (prefrontal#59).
    ///
    /// Takes envelope flags so the daemon-origin check can be enabled here in
    /// one place. Phase 2 requires first that every daemon a consumer can meet
    /// sets DAEMON_ORIGIN on these error frames, both landed and deployed;
    /// only then may this predicate require the bit. Requiring it sooner makes
    /// a new SDK against an older daemon stop evicting on a genuine
    /// `stale_route_epoch` — the failure this predicate is meant to prevent.
    ///
    /// The daemon emits these codes in `RouterError::to_error_frame` at
    /// `crates/subc-daemon/src/router.rs` (UnknownChannel and StaleRouteEpoch).
    pub fn is_established_route_dead(_flags: Flags, code: &str) -> bool {
        matches!(code, UNKNOWN_CHANNEL | STALE_ROUTE_EPOCH)
    }

    /// Whether an error proves a retryable credit refusal on the same route.
    /// A negotiated request window and daemon origin are both required: module
    /// errors, and errors on routes without the opt-in, prove no non-delivery.
    pub fn is_route_busy_retryable(flags: Flags, code: &str, route_opted_in: bool) -> bool {
        route_opted_in && flags.is_daemon_origin() && code == ROUTE_BUSY
    }

    #[cfg(test)]
    mod agent_command_tests {
        #[test]
        fn agent_declaration_refusals_have_explicit_retry_classes() {
            for (code, retry) in [
                ("agent_roots_full", true),
                ("busy", true),
                ("duplicate_correlation", true),
                ("declaration_closed", true),
                ("not_supervised", false),
                ("invalid_request", false),
                ("future_code", false),
            ] {
                assert_eq!(super::is_retryable_agent_commands(code), retry, "{code}");
            }
        }
    }
}

pub use frame::{Frame, FrameBuildError};

/// Why subc is draining a module or closing its client routes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RouteCloseReason {
    Reload,
    Restart,
    /// Authority changed; reopening immediately obtains the current attestation.
    AuthorityChanged,
    Disable,
    Crash,
    /// A live route became forbidden because newly attested capability metadata
    /// matched its supervised opening module's deny edge.
    CapabilityDenied,
    /// The route's scope ended: it expired, its owner ended it, or replaced it
    /// with a higher `scope_epoch` (a new session under the same ref).
    ScopeEnded,
    /// The route's opener is no longer a listed carrier of its scope, or the
    /// route's target was removed from that carrier's target list.
    ScopeCarrierRemoved,
    /// The scope's `delegates` went from true to false, or its `agent_id`,
    /// `on_behalf_of_agent`, `flow_id` or `run_id` changed.
    ScopeDelegationChanged,
    /// The scope's parent ended, so its stamp no longer names a live parent.
    ScopeParentEnded,
    /// The daemon itself is stopping, or its in-place upgrade will not carry
    /// this module. Anything the module keeps across its own restarts, such as
    /// a carried process group, ends with it.
    DaemonShutdown,
}

impl RouteCloseReason {
    /// Whether an opener may immediately reopen after this close.
    /// `DaemonShutdown` cannot reopen: the same daemon is no longer available.
    pub fn may_reopen(self) -> bool {
        matches!(self, Self::Reload | Self::Restart | Self::AuthorityChanged)
    }
}

/// `server.describe` capability permitting `accepts_close_reasons` on route opens.
/// Readers define the name before any daemon advertises support for it.
pub const ROUTE_CLOSE_REASONS_CAPABILITY: &str = "route-close-reasons/v1";

/// Per-route bind identity shared by client-facing and module-facing control.
///
/// Every field here is client-supplied and unattested. Use these claims for
/// attribution, never authorization; gate on the daemon-stamped [`Principal`]
/// instead.
///
/// Protocol 0.34 identities carry no project fields. For project-free openers,
/// project attribution comes from the admitted session [`scope::ScopeStamp`]'s
/// `workdir` and optional `project_id`; without these fields there is no project
/// attribution. During migration, daemon 0.39 also accepts legacy opener project
/// fields and prefers the legacy root over the scope workdir for internal root
/// attribution and compatibility bind fields. Decoding remains lenient so
/// readers can ignore project fields sent by older daemons during migration.
/// See [`scope::BIND_NO_PROJECT_CAPABILITY`] for target opt-in to project-free
/// bind identities.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct BindIdentity {
    pub harness: String,
    pub session: String,
    /// The opener's claim about the kind of build it is, sent on `route.open`.
    /// [`BUILD_CLASS_PRODUCTION`] marks a production build whose integrity the
    /// opener has verified.
    ///
    /// Like every other field here it is unattested. The daemon recognizes
    /// `callosum` as the caller module ID eligible for this claim. It honours
    /// the claim only when the opener's principal is
    /// `Reserved { module_id: "callosum" }`, and only the exact value
    /// [`BUILD_CLASS_PRODUCTION`]; any other value counts as absent. From any
    /// other opener it is ignored. The identity on `route.bind` never carries
    /// it. Targets declaring [`peer::PEER_BUILD_CAPABILITY`] receive the
    /// honoured production claim separately as [`peer::RouteBindPeer::peer_build`].
    ///
    /// An absent build-class claim is omitted from the wire. A reader that
    /// predates this field drops it, which grants nothing.
    /// Set it on the public field after [`BindIdentity::new`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_class: Option<String>,
}

/// The only [`BindIdentity::build_class`] value the daemon honours.
pub const BUILD_CLASS_PRODUCTION: &str = "production";

impl BindIdentity {
    /// Constructs a project-free attribution identity.
    ///
    /// Use this instead of a struct literal so future additive identity fields do
    /// not force construction-site migrations across the fleet.
    pub fn new(harness: impl Into<String>, session: impl Into<String>) -> Self {
        Self {
            harness: harness.into(),
            session: session.into(),
            build_class: None,
        }
    }
}

/// Caller fact stamped by subc on each route.bind relayed to a module.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Principal {
    /// A daemon-spawned module proved possession of its launch nonce.
    Reserved { module_id: String },
    /// No consumer identity was presented; the caller is a direct key-holder.
    Direct,
    /// Reserved vocabulary for a future degraded/no-key-auth mode.
    Unverified,
}

/// Explicit target for a route open/bind operation.
///
/// RouteTarget.kind ↔ ProviderRole mapping:
///
/// | RouteTarget.kind | required ProviderRole | disambiguator |
/// |---|---|---|
/// | `tool_provider` | `ToolProvider` | v1: ≤1 per module |
/// | `management_surface` | `ManagementSurface` | v1: ≤1 per module |
/// | `internal_service` | `InternalService` | `service_id` (multiple allowed) |
///
/// `ProviderRole::PipelineStage` is intentionally unroutable; pipeline modules
/// are wired by an orchestrator rather than opened directly by clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteTarget {
    ToolProvider {
        module_id: String,
    },
    ManagementSurface {
        module_id: String,
    },
    InternalService {
        module_id: String,
        service_id: String,
    },
}

/// Envelope protocol version this build speaks.
pub const PROTOCOL_VERSION: u8 = 2;

/// The version of THIS crate (`subc-protocol`) as compiled into the linking
/// binary — the fleet's shared wire-vocabulary version, and the value
/// `ManifestProvenance.wire_crate_version` declares. Not the version of a
/// module's own envelope or payload crates: those are different numbering
/// spaces, and declaring one here produces a confident wrong answer at any
/// version gate (insula shipped exactly that before the referent was written
/// down). `env!` makes it a property of the compiled binary, not of whatever
/// source tree sits beside it at run time.
pub const SUBC_PROTOCOL_CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Oldest envelope protocol version this build accepts.
pub const MIN_SUPPORTED_VERSION: u8 = 2;

/// Env var subc sets on each supervised child telling it the module_id it is
/// supervised under, so it can register under that id.
pub const SUBC_MODULE_ID_ENV: &str = "SUBC_MODULE_ID";

/// Env var subc sets, on each spawn of a `reserved` module only, to a fresh
/// one-time launch nonce. The child echoes it in `ModuleHelloBody::launch_nonce`;
/// subc accepts a reserved module_id's HELLO only when the nonce matches the one it
/// last injected for that id. Non-reserved modules never receive it.
pub const SUBC_LAUNCH_NONCE_ENV: &str = "SUBC_LAUNCH_NONCE";

/// Fixed header length for `PROTOCOL_VERSION` 2.
pub const HEADER_LEN: usize = 21;

/// Bytes of the frozen prefix (`len` u32 + `ver` u8) that are stable across
/// every envelope version. A reader needs only these to learn the version and
/// thus the full header length.
pub const FROZEN_PREFIX_LEN: usize = 5;

/// Maximum frame body accepted before allocation.
///
/// This 64 MiB starting cap prevents a malformed header from forcing an
/// unbounded allocation. Future protocol versions can negotiate or encode a
/// different cap while preserving the frozen prefix.
pub const MAX_FRAME_BODY_LEN: u32 = 64 * 1024 * 1024;

/// Largest frame, `HEADER_LEN` included, that the daemon delivers from a module
/// to a client: a reply, stream frame, error, reverse request or push. A module
/// sizes what it sends to a client against this, not against
/// `MAX_FRAME_BODY_LEN`.
///
/// A larger module frame is never forwarded to the client. A reply, stream
/// frame or error that is too large ends its request with a `frame_too_large`
/// error; a reverse request that is too large is answered with an error to the
/// module; an unsolicited push that is too large closes the client connection.
///
/// Requests from a client to a module are not held to this limit; they are
/// bounded only by `MAX_FRAME_BODY_LEN`.
pub const MAX_DELIVERED_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Canonical JSON body for all subc-generated `ERROR` frames.
///
/// `detail` is an optional machine-parsable surface for refusals whose remedy
/// needs more than a code (e.g. a producer-published backoff number, an
/// observed-vs-configured size pair). Absent detail serializes to nothing, so
/// bodies without it are byte-identical to the pre-detail wire and older
/// readers simply never see the field. Producers document each code's detail
/// fields where the code is defined; `detail` must never carry secrets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

/// Credit snapshot attached to a daemon's never-forwarded `route_busy` error.
/// `request_in_flight` counts all admitted requests, including watches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteBusyDetail {
    pub reason: String,
    pub request_in_flight: usize,
    pub watch_in_flight: usize,
    pub request_window: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_window: Option<usize>,
}

impl ErrorBody {
    /// A detail-less error body; the common case.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    /// Attach a machine-parsable detail object to this error.
    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }

    /// A pre-send refusal while the daemon is upgrading or the target is
    /// waiting to resume. The rejected request never reached the module.
    pub fn module_reloading_for_daemon_upgrade(message: impl Into<String>) -> Self {
        Self::new(error_codes::MODULE_RELOADING, message)
            .with_detail(serde_json::json!({ "reason": "daemon_upgrade" }))
    }
}

/// Module-to-subc `HELLO` body used during module registration.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ModuleHelloBody {
    pub manifest: manifest::ModuleManifest,
    pub protocol_ver: u8,
    #[serde(default)]
    pub control_ops: Option<Vec<String>>,
    /// One-time launch nonce, echoed back from the `SUBC_LAUNCH_NONCE` environment
    /// variable the daemon injected when it spawned this process. Only a daemon-spawned
    /// process for a `reserved` module receives a nonce; subc accepts a reserved
    /// `module_id`'s HELLO only when this matches the nonce it last injected for that
    /// id, so a different process cannot register as a reserved module while the real
    /// one is down/restarting. Absent (`serde(default)`) for non-reserved modules and
    /// self-connecting providers, which are never nonce-checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_nonce: Option<String>,
    /// Capabilities of the module connection, separate from provider declarations.
    #[serde(default, skip_serializing_if = "no_module_capabilities")]
    pub module_capabilities: Option<Vec<String>>,
    /// Credential from the last HELLO_ACK, sent on a local resume HELLO instead of a launch nonce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
}

fn no_module_capabilities(capabilities: &Option<Vec<String>>) -> bool {
    capabilities.as_ref().is_none_or(Vec::is_empty)
}

// A derived Debug would expose the module's registration credentials in logs and panics.
impl fmt::Debug for ModuleHelloBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModuleHelloBody")
            .field("manifest", &self.manifest)
            .field("protocol_ver", &self.protocol_ver)
            .field("control_ops", &self.control_ops)
            .field(
                "launch_nonce",
                &self
                    .launch_nonce
                    .as_ref()
                    .map(|nonce| format!("<{} bytes redacted>", nonce.len())),
            )
            .field("module_capabilities", &self.module_capabilities)
            .field(
                "resume_token",
                &self.resume_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// subc-to-module `HELLO_ACK` body used during module registration.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuleHelloAckBody {
    pub negotiated_ver: u8,
    pub subc_ops: Vec<String>,
    pub subc_capabilities: Vec<String>,
    /// The module's resolved storage descriptor, when the daemon's central config
    /// configures managed storage. Carried opaquely here (subc-protocol stays a
    /// thin wire crate with no storage/database dependency); a module that uses
    /// managed storage deserializes it into `cortexkit_store_types::StorageDescriptor`
    /// and hands it to `cortexkit-store`. Absent when no storage is configured, and
    /// `serde(default)` so an older module simply ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<serde_json::Value>,
    /// The daemon's machine id (see [`MachineId`]): a name for this machine,
    /// never an authority. Nothing may admit a peer, grant trust or skip a check
    /// because two messages carry the same value.
    ///
    /// Carried as a plain string so one malformed value cannot fail the whole
    /// registration reply; a module validates it with [`MachineId::parse`].
    /// Absent from a daemon that predates the machine id, which a module must
    /// read as exactly that, never as "no machine" and never as a reason to mint
    /// its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// Credential for the next local resume: 32 random bytes in unpadded base64url.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
}

impl fmt::Debug for ModuleHelloAckBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModuleHelloAckBody")
            .field("negotiated_ver", &self.negotiated_ver)
            .field("subc_ops", &self.subc_ops)
            .field("subc_capabilities", &self.subc_capabilities)
            .field("storage", &self.storage)
            .field("machine_id", &self.machine_id)
            .field(
                "resume_token",
                &self.resume_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Frame kind (`type` byte at offset 5).
///
/// `CANCEL`, `PING`, `PONG`, and `GOODBYE` are pure-header frames (`len == 0`);
/// only `HELLO`/`HELLO_ACK` and the RPC payloads carry bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Request = 0,
    Response = 1,
    Push = 2,
    StreamData = 3,
    StreamEnd = 4,
    Error = 5,
    Cancel = 6,
    Ping = 7,
    Pong = 8,
    Hello = 9,
    HelloAck = 10,
    Goodbye = 11,
}

impl FrameType {
    /// Map the raw `type` byte to a `FrameType`, or `None` if unknown.
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Request,
            1 => Self::Response,
            2 => Self::Push,
            3 => Self::StreamData,
            4 => Self::StreamEnd,
            5 => Self::Error,
            6 => Self::Cancel,
            7 => Self::Ping,
            8 => Self::Pong,
            9 => Self::Hello,
            10 => Self::HelloAck,
            11 => Self::Goodbye,
            _ => return None,
        })
    }

    pub fn is_pure_header(self) -> bool {
        matches!(self, Self::Cancel | Self::Ping | Self::Pong | Self::Goodbye)
    }
}

/// Scheduling priority carried in `flags` bits 1-2. subc schedules on this
/// without parsing the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Priority {
    Passive = 0,
    Interactive = 1,
    Background = 2,
}

impl Priority {
    fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Passive,
            1 => Self::Interactive,
            2 => Self::Background,
            _ => return None,
        })
    }
}

/// Admission behavior carried in `flags` bits 4-5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AdmissionClass {
    Normal = 0,
    Expedite = 1,
    Sheddable = 2,
}

impl AdmissionClass {
    fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            0 => Self::Normal,
            1 => Self::Expedite,
            2 => Self::Sheddable,
            _ => return None,
        })
    }
}

const FLAG_BINARY: u8 = 0b0000_0001; // bit 0
const FLAG_PRIORITY_MASK: u8 = 0b0000_0110; // bits 1-2
const FLAG_PRIORITY_SHIFT: u8 = 1;
const FLAG_LAST: u8 = 0b0000_1000; // bit 3
const FLAG_ADMISSION_MASK: u8 = 0b0011_0000; // bits 4-5
const FLAG_ADMISSION_SHIFT: u8 = 4;
pub const FLAG_DAEMON_ORIGIN: u8 = 0b0100_0000;
/// A request credit the client explicitly declares as a held-open subscription.
pub const FLAG_SUBSCRIPTION: u8 = 0b1000_0000;

/// The `flags` byte (offset 6): binary, priority, last, admission, daemon origin, subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags(pub u8);

impl Flags {
    /// Build flags with the default [`AdmissionClass::Normal`] class.
    pub fn new(binary: bool, priority: Priority, last: bool) -> Self {
        let mut b = 0u8;
        if binary {
            b |= FLAG_BINARY;
        }
        b |= (priority as u8) << FLAG_PRIORITY_SHIFT;
        if last {
            b |= FLAG_LAST;
        }
        Flags(b)
    }

    /// Return these flags with a typed admission class.
    pub fn with_admission_class(mut self, admission_class: AdmissionClass) -> Self {
        self.0 =
            (self.0 & !FLAG_ADMISSION_MASK) | ((admission_class as u8) << FLAG_ADMISSION_SHIFT);
        self
    }

    /// Body is raw bytes (bulk lane) rather than JSON-RPC.
    pub fn is_binary(self) -> bool {
        self.0 & FLAG_BINARY != 0
    }

    /// Final frame of a streamed message.
    pub fn is_last(self) -> bool {
        self.0 & FLAG_LAST != 0
    }

    /// Decode the priority bits, or `None` if they hold a reserved value.
    pub fn priority(self) -> Option<Priority> {
        Priority::from_bits((self.0 & FLAG_PRIORITY_MASK) >> FLAG_PRIORITY_SHIFT)
    }

    /// Decode the admission-class bits, or `None` if they hold `0b11`.
    pub fn admission_class(self) -> Option<AdmissionClass> {
        AdmissionClass::from_bits((self.0 & FLAG_ADMISSION_MASK) >> FLAG_ADMISSION_SHIFT)
    }

    /// True when a request was explicitly opened as a held-open subscription.
    pub fn is_subscription(self) -> bool {
        self.0 & FLAG_SUBSCRIPTION != 0
    }

    /// True when the frame was authored by the daemon.
    pub fn is_daemon_origin(self) -> bool {
        self.0 & FLAG_DAEMON_ORIGIN != 0
    }

    /// Return these flags with daemon origin asserted.
    pub fn with_daemon_origin(mut self) -> Self {
        self.0 |= FLAG_DAEMON_ORIGIN;
        self
    }

    /// Return these flags with daemon origin cleared.
    pub fn without_daemon_origin(self) -> Self {
        Self(self.0 & !FLAG_DAEMON_ORIGIN)
    }
}

/// A decoded envelope header. The body is the `len` bytes that follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeHeader {
    /// Number of body bytes after the header.
    pub len: u32,
    /// Envelope version.
    pub ver: u8,
    /// Frame kind.
    pub ty: FrameType,
    /// Flag bits.
    pub flags: Flags,
    /// Sender-local route slot; 0 is the control channel.
    pub channel: u16,
    /// Sender-local binding epoch; 0 is reserved for the control channel.
    pub epoch: u32,
    /// Correlation id.
    pub corr: u64,
}

impl EnvelopeHeader {
    /// Serialize the header to its fixed 21-byte little-endian form.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut buf = [0u8; HEADER_LEN];
        buf[0..4].copy_from_slice(&self.len.to_le_bytes());
        buf[4] = self.ver;
        buf[5] = self.ty as u8;
        buf[6] = self.flags.0;
        buf[7..9].copy_from_slice(&self.channel.to_le_bytes());
        buf[9..13].copy_from_slice(&self.epoch.to_le_bytes());
        buf[13..21].copy_from_slice(&self.corr.to_le_bytes());
        buf
    }
}

/// Why a header could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Fewer than `FROZEN_PREFIX_LEN` bytes — cannot even read `len`/`ver`.
    TooShortForPrefix { have: usize },
    /// `ver` is not a version this build understands.
    UnsupportedVersion { ver: u8 },
    /// Version known but fewer than its header length is present.
    TooShortForHeader { have: usize, need: usize },
    /// `type` byte is not a known `FrameType`.
    UnknownFrameType { byte: u8 },
    /// A reserved flag bit is set (retained for older decoder error compatibility).
    ReservedFlagBits { flags: u8 },
    /// Priority bits 1-2 hold the reserved value `0b11`.
    ReservedPriorityBits { flags: u8 },
    /// Admission bits 4-5 hold the reserved value `0b11`.
    ReservedAdmissionClass { flags: u8 },
    /// SHEDDABLE is set on a frame type that must be delivered.
    SheddableIllegalFrameType { ty: FrameType, flags: u8 },
    /// Channel 0 carried an epoch other than its reserved epoch 0.
    NonzeroEpochOnControlChannel { epoch: u32 },
    /// A pure-header frame declared body bytes.
    PureHeaderFrameWithBody { ty: FrameType, len: u32 },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShortForPrefix { have } => {
                write!(f, "header shorter than frozen prefix: have {have} bytes")
            }
            Self::UnsupportedVersion { ver } => write!(f, "unsupported envelope version {ver}"),
            Self::TooShortForHeader { have, need } => {
                write!(
                    f,
                    "header too short for version: have {have} bytes, need {need}"
                )
            }
            Self::UnknownFrameType { byte } => write!(f, "unknown frame type byte {byte}"),
            Self::ReservedFlagBits { flags } => {
                write!(f, "reserved flag bits set in flags 0b{flags:08b}")
            }
            Self::ReservedPriorityBits { flags } => {
                write!(f, "reserved priority bits set in flags 0b{flags:08b}")
            }
            Self::ReservedAdmissionClass { flags } => {
                write!(f, "reserved admission class set in flags 0b{flags:08b}")
            }
            Self::SheddableIllegalFrameType { ty, flags } => write!(
                f,
                "SHEDDABLE admission class is illegal on {ty:?} in flags 0b{flags:08b}"
            ),
            Self::NonzeroEpochOnControlChannel { epoch } => {
                write!(f, "control channel carried nonzero epoch {epoch}")
            }
            Self::PureHeaderFrameWithBody { ty, len } => {
                write!(
                    f,
                    "pure-header frame {ty:?} declared non-zero body length {len}"
                )
            }
        }
    }
}

impl Error for DecodeError {}

/// How many header bytes a given envelope version occupies. Driven by the
/// frozen prefix: read `ver`, then learn the full header length here.
fn header_len_for_version(ver: u8) -> Option<usize> {
    match ver {
        PROTOCOL_VERSION => Some(HEADER_LEN),
        _ => None,
    }
}

/// Decode an envelope header from the front of `bytes`, following the
/// frozen-prefix discipline:
/// 1. need at least the 5-byte prefix to read `len` + `ver`;
/// 2. dispatch the full header length on `ver`;
/// 3. need the full header present; then parse the rest.
///
/// Never panics on malformed input — returns a typed [`DecodeError`].
pub fn decode_header(bytes: &[u8]) -> Result<EnvelopeHeader, DecodeError> {
    if bytes.len() < FROZEN_PREFIX_LEN {
        return Err(DecodeError::TooShortForPrefix { have: bytes.len() });
    }
    let ver = bytes[4];
    let need = header_len_for_version(ver).ok_or(DecodeError::UnsupportedVersion { ver })?;
    if bytes.len() < need {
        return Err(DecodeError::TooShortForHeader {
            have: bytes.len(),
            need,
        });
    }

    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let ty =
        FrameType::from_u8(bytes[5]).ok_or(DecodeError::UnknownFrameType { byte: bytes[5] })?;
    let flags = Flags(bytes[6]);
    if flags.priority().is_none() {
        return Err(DecodeError::ReservedPriorityBits { flags: bytes[6] });
    }
    let admission_class = flags
        .admission_class()
        .ok_or(DecodeError::ReservedAdmissionClass { flags: bytes[6] })?;
    if admission_class == AdmissionClass::Sheddable
        && !matches!(ty, FrameType::Push | FrameType::StreamData)
    {
        return Err(DecodeError::SheddableIllegalFrameType {
            ty,
            flags: bytes[6],
        });
    }
    if ty.is_pure_header() && len != 0 {
        return Err(DecodeError::PureHeaderFrameWithBody { ty, len });
    }
    let channel = u16::from_le_bytes([bytes[7], bytes[8]]);
    let epoch = u32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]);
    if channel == 0 && epoch != 0 {
        return Err(DecodeError::NonzeroEpochOnControlChannel { epoch });
    }
    let corr = u64::from_le_bytes([
        bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19], bytes[20],
    ]);

    Ok(EnvelopeHeader {
        len,
        ver,
        ty,
        flags,
        channel,
        epoch,
        corr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_open_refusal_retries_unless_recovery_is_explicitly_false() {
        use error_codes::{is_retryable_route_open_refusal, TARGET_UNAVAILABLE, UNKNOWN_MODULE};
        use serde_json::json;

        for (code, detail, retryable) in [
            (
                TARGET_UNAVAILABLE,
                Some(json!({"expected_back": false})),
                false,
            ),
            (
                TARGET_UNAVAILABLE,
                Some(json!({"expected_back": true})),
                true,
            ),
            (TARGET_UNAVAILABLE, None, true),
            (TARGET_UNAVAILABLE, Some(json!({"state": "disabled"})), true),
            (
                TARGET_UNAVAILABLE,
                Some(json!({"expected_back": "false"})),
                true,
            ),
            (UNKNOWN_MODULE, Some(json!({"expected_back": true})), false),
        ] {
            let mut error = ErrorBody::new(code, "route refused");
            error.detail = detail;
            assert_eq!(
                is_retryable_route_open_refusal(&error),
                retryable,
                "{error:?}"
            );
        }
    }

    fn hdr(len: u32, ty: FrameType, flags: Flags, channel: u16, corr: u64) -> EnvelopeHeader {
        hdr_with_epoch(len, ty, flags, channel, u32::from(channel != 0), corr)
    }

    fn hdr_with_epoch(
        len: u32,
        ty: FrameType,
        flags: Flags,
        channel: u16,
        epoch: u32,
        corr: u64,
    ) -> EnvelopeHeader {
        EnvelopeHeader {
            len,
            ver: PROTOCOL_VERSION,
            ty,
            flags,
            channel,
            epoch,
            corr,
        }
    }

    /// Modules size their replies against this limit and the TypeScript and
    /// Swift clients mirror it, so changing it must be a deliberate edit here
    /// as well as in the constant.
    #[test]
    fn max_delivered_frame_len_is_four_mebibytes_including_the_header() {
        assert_eq!(MAX_DELIVERED_FRAME_LEN, 4_194_304);
    }

    #[test]
    fn bind_identity_round_trips_json() {
        let identity = BindIdentity::new("opencode", "session-1");

        let encoded = serde_json::to_vec(&identity).unwrap();
        let decoded: BindIdentity = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded, identity);
    }

    #[test]
    fn legacy_bind_identity_project_fields_are_ignored() {
        let decoded: BindIdentity = serde_json::from_value(serde_json::json!({
            "project_root": "/tmp/project",
            "project_id": "pj-a1b2c3d4",
            "harness": "opencode",
            "session": "session-1"
        }))
        .unwrap();

        assert_eq!(decoded, BindIdentity::new("opencode", "session-1"));
    }

    #[test]
    fn bind_identity_omits_both_project_fields() {
        let encoded = serde_json::to_value(BindIdentity::new("opencode", "session-1")).unwrap();

        assert!(encoded.get("project_id").is_none());
        assert!(encoded.get("project_root").is_none());
    }

    #[test]
    fn wire_crate_version_is_a_numeric_three_component_version() {
        let components = SUBC_PROTOCOL_CRATE_VERSION.split('.').collect::<Vec<_>>();

        assert!(!SUBC_PROTOCOL_CRATE_VERSION.is_empty());
        assert_eq!(components.len(), 3);
        assert!(components
            .iter()
            .all(|component| !component.is_empty() && component.parse::<u64>().is_ok()));
    }

    #[test]
    fn route_target_variants_round_trip_json() {
        let targets = [
            RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            RouteTarget::ManagementSurface {
                module_id: "memory".to_string(),
            },
            RouteTarget::InternalService {
                module_id: "bus".to_string(),
                service_id: "dm".to_string(),
            },
        ];

        for target in targets {
            let encoded = serde_json::to_vec(&target).unwrap();
            let decoded: RouteTarget = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, target);
        }
    }

    #[test]
    fn error_body_round_trips_json() {
        let body = ErrorBody {
            code: "config_divergence".to_string(),
            message: "active config differs".to_string(),
            detail: None,
        };

        let encoded = serde_json::to_vec(&body).unwrap();
        let decoded: ErrorBody = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded, body);
    }

    #[test]
    fn round_trip_request() {
        let h = hdr(
            1234,
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            42,
            0xDEAD_BEEF_0000_0001,
        );
        let decoded = decode_header(&h.encode()).unwrap();
        assert_eq!(h, decoded);
    }

    #[test]
    fn round_trip_all_frame_types() {
        for b in 0u8..=11 {
            let ty = FrameType::from_u8(b).unwrap();
            let h = hdr(0, ty, Flags::new(false, Priority::Passive, false), 0, 0);
            assert_eq!(decode_header(&h.encode()).unwrap().ty, ty);
        }
    }

    #[test]
    fn pure_header_frame_has_zero_len() {
        // CANCEL carries only header (len = 0) + the target corr.
        let h = hdr(
            0,
            FrameType::Cancel,
            Flags::new(false, Priority::Passive, false),
            7,
            99,
        );
        let d = decode_header(&h.encode()).unwrap();
        assert_eq!(d.len, 0);
        assert_eq!(d.corr, 99);
    }

    #[test]
    fn flags_round_trip() {
        let f = Flags::new(true, Priority::Background, true)
            .with_admission_class(AdmissionClass::Expedite);
        assert!(f.is_binary());
        assert!(f.is_last());
        assert_eq!(f.priority(), Some(Priority::Background));
        assert_eq!(f.admission_class(), Some(AdmissionClass::Expedite));
        let h = hdr(8, FrameType::StreamData, f, 1, 1);
        assert_eq!(decode_header(&h.encode()).unwrap().flags, f);
    }

    #[test]
    fn daemon_origin_flags_decode_and_round_trip() {
        let old = hdr(0, FrameType::Error, Flags(0), 7, 1);
        let old_decoded = decode_header(&old.encode()).unwrap();
        assert!(!old_decoded.flags.is_daemon_origin());

        let daemon = hdr(0, FrameType::Error, Flags(0).with_daemon_origin(), 7, 1);
        let daemon_decoded = decode_header(&daemon.encode()).unwrap();
        assert!(daemon_decoded.flags.is_daemon_origin());
        assert_eq!(daemon_decoded.flags.without_daemon_origin(), Flags(0));
        assert!(Flags(0).with_daemon_origin().is_daemon_origin());
    }

    #[test]
    fn little_endian_and_frozen_prefix_layout() {
        let h = hdr_with_epoch(
            0x0403_0201,
            FrameType::Request,
            Flags(0),
            0x0605,
            0x0a09_0807,
            0x1211_100f_0e0d_0c0b,
        );
        let buf = h.encode();
        assert_eq!(&buf[0..4], &[1, 2, 3, 4]);
        assert_eq!(buf[4], PROTOCOL_VERSION);
        assert_eq!(&buf[7..9], &[5, 6]);
        assert_eq!(&buf[9..13], &[7, 8, 9, 10]);
        assert_eq!(&buf[13..21], &[11, 12, 13, 14, 15, 16, 17, 18]);
        assert_eq!(buf.len(), HEADER_LEN);
    }

    #[test]
    fn reject_too_short_for_prefix() {
        assert_eq!(
            decode_header(&[0, 0, 0, 0]),
            Err(DecodeError::TooShortForPrefix { have: 4 })
        );
    }

    #[test]
    fn reject_too_short_for_header() {
        // Valid 5-byte prefix but the v2 header is truncated.
        let mut b = [0u8; 10];
        b[4] = PROTOCOL_VERSION;
        assert_eq!(
            decode_header(&b),
            Err(DecodeError::TooShortForHeader {
                have: 10,
                need: HEADER_LEN
            })
        );
    }

    #[test]
    fn reject_unsupported_version() {
        let mut b = [0u8; HEADER_LEN];
        b[4] = 1;
        assert_eq!(
            decode_header(&b),
            Err(DecodeError::UnsupportedVersion { ver: 1 })
        );
    }

    #[test]
    fn reject_unknown_frame_type() {
        let mut b = [0u8; HEADER_LEN];
        b[4] = PROTOCOL_VERSION;
        b[5] = 99;
        assert_eq!(
            decode_header(&b),
            Err(DecodeError::UnknownFrameType { byte: 99 })
        );
    }

    #[test]
    fn subscription_flag_decodes_and_tags_the_request() {
        let mut b = [0u8; HEADER_LEN];
        b[4] = PROTOCOL_VERSION;
        b[5] = FrameType::Request as u8;
        b[6] = FLAG_SUBSCRIPTION;
        let decoded = decode_header(&b).unwrap();
        assert!(decoded.flags.is_subscription());
    }

    #[test]
    fn reject_reserved_priority_bits() {
        let mut b = [0u8; HEADER_LEN];
        b[4] = PROTOCOL_VERSION;
        b[5] = FrameType::Request as u8;
        b[6] = 0b0000_0110; // priority bits 1-2 are reserved value 0b11
        assert_eq!(
            decode_header(&b),
            Err(DecodeError::ReservedPriorityBits { flags: 0b0000_0110 })
        );
    }

    #[test]
    fn reject_pure_header_frame_with_body_len() {
        let h = hdr(
            1,
            FrameType::Ping,
            Flags::new(false, Priority::Passive, false),
            0,
            1,
        );
        assert_eq!(
            decode_header(&h.encode()),
            Err(DecodeError::PureHeaderFrameWithBody {
                ty: FrameType::Ping,
                len: 1
            })
        );
    }

    #[test]
    fn epoch_boundaries_round_trip() {
        for (channel, epoch) in [(0, 0), (1, 1), (u16::MAX, u32::MAX)] {
            let h = hdr_with_epoch(
                0,
                FrameType::Request,
                Flags::new(false, Priority::Passive, false),
                channel,
                epoch,
                9,
            );
            assert_eq!(decode_header(&h.encode()).unwrap(), h);
        }
    }

    #[test]
    fn admission_classes_accept_three_values_and_reject_reserved_value() {
        for (ty, admission_class) in [
            (FrameType::Request, AdmissionClass::Normal),
            (FrameType::Request, AdmissionClass::Expedite),
            (FrameType::Push, AdmissionClass::Sheddable),
            (FrameType::StreamData, AdmissionClass::Sheddable),
        ] {
            let flags = Flags::new(false, Priority::Interactive, false)
                .with_admission_class(admission_class);
            let h = hdr(0, ty, flags, 1, 2);
            assert_eq!(decode_header(&h.encode()).unwrap().flags, flags);
        }

        let mut h = hdr(
            0,
            FrameType::Push,
            Flags::new(false, Priority::Passive, false),
            1,
            2,
        )
        .encode();
        h[6] |= 0b0011_0000;
        assert_eq!(
            decode_header(&h),
            Err(DecodeError::ReservedAdmissionClass { flags: h[6] })
        );
    }

    #[test]
    fn sheddable_rejected_on_every_illegal_frame_type() {
        let flags = Flags::new(false, Priority::Passive, false)
            .with_admission_class(AdmissionClass::Sheddable);
        for ty in [
            FrameType::Request,
            FrameType::Response,
            FrameType::StreamEnd,
            FrameType::Error,
            FrameType::Cancel,
            FrameType::Ping,
            FrameType::Pong,
            FrameType::Hello,
            FrameType::HelloAck,
            FrameType::Goodbye,
        ] {
            let h = hdr(0, ty, flags, 1, 2);
            assert_eq!(
                decode_header(&h.encode()),
                Err(DecodeError::SheddableIllegalFrameType { ty, flags: flags.0 })
            );
        }
    }

    #[test]
    fn nonzero_epoch_on_control_channel_is_rejected() {
        let h = hdr_with_epoch(
            0,
            FrameType::Request,
            Flags::new(false, Priority::Passive, false),
            0,
            u32::MAX,
            2,
        );
        assert_eq!(
            decode_header(&h.encode()),
            Err(DecodeError::NonzeroEpochOnControlChannel { epoch: u32::MAX })
        );
    }
}

#[cfg(test)]
mod launch_nonce_redaction_tests {
    use super::*;

    #[test]
    fn hello_body_debug_never_prints_the_nonce() {
        let body = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest: manifest::ModuleManifest::builder("broca", "0.1.0").build(),
            protocol_ver: 2,
            control_ops: None,
            launch_nonce: Some("nonce-f00dfeed1234abcd".to_string()),
        };
        let printed = format!("{body:?}");
        assert!(printed.contains("broca"), "{printed}");
        assert!(
            !printed.contains("nonce-f00dfeed1234abcd"),
            "launch nonce printed: {printed}"
        );
    }
}
