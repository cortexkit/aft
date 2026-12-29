# Changelog

## 0.40.28

- `approver.read` returns the approval list and its revision. `approver.changed` carries only the revision to a module that opted in.
- Add the optional `confined` peer fact to route binds, preserving unfamiliar status words.
- Add `attributes.personal` to scope records and stamps, with terminal refusal codes for personal scope capability and epoch mismatches.
- `module.drain_waiting` reports anonymous steps to a service that advertises `drain-waiting/v1`.

## 0.40.27

- `PresenceResult` describes the `presence.result` push for a relay that advertises `presence-result/v1`.

## 0.40.26

- `consent::NOTE_RESTORES_THE_FILE`: the code of a card whose "no" puts the approved contents back.
- `ConsentRequest::fresh_answer` asks Connected Devices for a fresh answer to a refiled settings card instead of recovering its previous answer.

## 0.40.25

- Scopes can opt into billing to a verified parent. The wire records and stamps carry `billed_to_parent`; route opens can retry while the parent link waits, but not after it ends.

## 0.40.24

- `approver`: the control bodies with which Connected Devices tells the service the keys that may approve on this computer (`approver.take_over`, `approver.offer`, `approver.end`, `approver.announced`), and `ApprovalProof`, the signed statement beside a yes. `ConsentResponse`, `PresenceReply` and `PresenceReviewAnswer` carry it as `proof`; `OperatorConfirmRequest` gets `approver_pairing` and `approver_key`.

## 0.40.23

- Add the module-facing `restore-run/v1` control bodies and re-export the shared restore plan and run shapes.
- `TrustKeysGet`, `TrustKeysReply` and their types no longer need the feature `key-list`, which has no effect any more.

## 0.40.22

- `consent::CONSENT_STRICT_V1` (`consent.strict/v1`): the control op name by which an approval surface says that a yes counts only for what the person could see. The service sends settings cards to no other surface.

## 0.40.21

- Operator confirmations and paired-device presence requests can carry a phrase beside the required English summary.

## 0.40.20

- A `ConsentRequest` can say what its `note` means as a code, too (`note_code`), so that an app can say it in the person's language. The first one is `leaves_the_file`.

## 0.40.19

- Add `HealthAnswer` for health replies with optional causes, without changing `HealthReport` or the legacy control response.

## 0.40.18

- The `policy_root` module and the `policy_root.get` / `policy_root.rotate` variants of `ModuleControlRequestFromModule` and `ModuleControlResponseToModule` are marked deprecated. The daemon removed these operations and agent policy roots; module permissions come from shared permission records now. The types, constants and helpers stay and still read and write their old wire shape, so nothing breaks and nobody has to change stored or recorded data.

## 0.40.17

- `ConsentRequest` has the optional members `answers` (`ConsentAnswer`, with the ids `ANSWER_APPROVE` and `ANSWER_DECLINE`) and `note`: what a card's two answers do, in words, where the words that the app usually puts on the buttons would mislead. Read them with `answer_words`, which returns nothing unless both are as the contract says. The card's digest doesn't cover these two members, the replies stay the same, and older readers ignore them.

## 0.40.16

- `FleetRecordState` reads a state that it doesn't know as `Unknown`, so one new word no longer makes a whole `config.fleet_deliver` reply unreadable. Treat such a record as unanswered.
- Add the `os_permission_granted` reason for `module.restart_self`, for a permission that only a new process can use.
- Add `session::ConfigEditNote` and `ConfigEditNoteReply` for the new operation `config.edit_note` (`CONFIG_EDIT_NOTE_OP`): Agent Foundational Toolkit tells the service which agent changed a settings file, and with a file tool or while a command ran.
- `ConsentRequest` has the optional members `authors` (`ConfigPlanAuthor`) and `field_authors` (`ConfigAuthorRow`): who changed the settings files on an approval card, with one row for every change in the plan's order. Set them with `with_authors`. The digest doesn't cover them, and older readers ignore them.

## 0.40.15

- Add `fleet_settings::FLEET_SETTING_LIST_CAPABILITY` (`fleet-setting-list/v1`): the daemon reads shared settings that one signature covers together.

## 0.40.14

- Add approval cards without an end: a surface that lists `CONSENT_WAITS_V1` (`consent.waits/v1`) in its `control_ops` gets `ConsentRequest::waits` set to `true` and keeps the card until somebody answers. `ConsentRequest::replaces` names the waiting card whose place a new one takes. Requests without the members have the same bytes as before.
- `ConsentDecision` has the new value `Expired` (`expired`) for a card that ended without a person's answer. `Declined` is only ever a person's "no".
- Add the refusal code `approval_plan_too_large` (`APPROVAL_PLAN_TOO_LARGE`): the plan doesn't fit on an approval card.

## 0.40.13

- `ConfigView` has the optional members `left_out` and `more_left_out`: pieces of a project's settings file that this computer doesn't use, each a `ConfigLeftOut` with path, code and a finished sentence. When one of them is present, the project layer's `bytes` and `digest` are those of the rest of the file, and not of the file on disk. The same holds for the project layer in `config.review`.
- `ConfigViewProblem` has an optional `detail` string member, omitted from JSON when absent. It holds a plain-text explanation for a refusal that `pointer` and `rule` don't describe on their own (such as keys written twice in a settings file). `code`, `pointer` and `rule` are unchanged and `detail` never carries setting values.
- Add the `module.restart_self` bodies `ModuleRestartSelf` and `ModuleRestartSelfReply`, with which a module asks the daemon for one planned restart of itself, the reason `declaration_changed` and the refusal code `restart_self_refused`.
- `ConsentRequest` has the optional members `field_directions` and `field_texts` beside the plan: whether each change loosens a protection, and each change in words. Set them with `with_field_directions` and `with_field_texts`. Each has one row for every entry of `plan.changeset.fields`, in the same order, or is empty. The digest doesn't cover them, and `is_consistent` stays as it was. Older readers ignore them.
- Add the optional manifest member `hooks` with the types `hooks::ModuleHooks` and `hooks::HookEntry`: what a module does in chats, for the person to allow before anything happens. Set it with `ModuleManifestBuilder::hooks`; the constructors refuse a wrong shape. An entry says also what happens while the module isn't running (`on_unavailable`) and whether the module gets the data that a tool returns for programs (`reads_structured`, declared with `HookEntry::post_tool_reading_structured`). Entries with unknown names or members are kept as declared. A list that can't be read never refuses HELLO: it stays present as malformed, `ModuleHooks::entries` returns the reason, and on the wire it is `{"malformed": "<reason>"}`. Manifests without `hooks` have the same bytes as before.

## 0.40.12

- No change in behaviour: its dependencies are newer.

## 0.40.11

- No change in the library: a test dependency is newer.

## 0.40.10

- An `operator.confirm` request can say that only a person at this computer may answer: `OperatorConfirmRequest::with_answer_at_this_computer()` sets the new optional member `answer_at`. The reply then has `answered_at` and `interactive`; `interactive` is `true` only when a person confirmed in a prompt that this computer really showed. A service that understands the member advertises `operator-confirm-answer-at/v1` in `HELLO_ACK.subc_capabilities`. An unknown value stays readable as `OperatorConfirmAnswerAt::Unknown`, and `null` doesn't decode. Requests and replies without the members have the same bytes as before.

## 0.40.9

- Add the `trust.keys_get` request and reply bodies behind the new `key-list` feature, which is off by default. The reply carries the exact bytes of the signed key-list envelope and the outcome of a requested refresh.

## 0.40.8

- Decode and round-trip unrecognized settings source layers in `ConfigView`. The existing `sources` map still holds known layers; `source_layers()` also reports retained unknown names.

## 0.40.7

- Add negotiated operator review requests, replies and paired-device presence bodies, with validation and canonical review encoding and verification. Summary-only confirmation bodies retain their existing wire shapes.
- The any-device `presence.request` carries `opened_by` with a review (`AnyDevicePresenceRequest::with_review` takes it), so every header field a device compares is on the frame.

## 0.40.6

- Refuse manifests at HELLO when a display name, module name, operation title, or group title contains a line or paragraph separator or a disallowed invisible formatting character. The same characters are no longer accepted in federated peer names.

## 0.40.5

- Add a presence request for any paired device, and let the reply name the device that answered. Existing device-route requests and replies still work.

## 0.40.4

- Add Windows module request and reply bodies for `app.launch_suspended` and `app.launch_settled` and the `app-launch-suspended/v1` capability token.

## 0.40.3

- Add the `config.fleet_deliver` module request
  (`ModuleControlRequestFromModule::FleetDeliver`) and its reply
  `fleet_settings::FleetDeliverResponse`, which carry fleet setting records,
  the fleet's device keys and one result per record.

## 0.40.2

- Add optional saved settings view diagnostics to the `config.declare` receipt. Receipts without diagnostics retain their existing bytes.

## 0.40.1

- Recognize `fleet` as a known layer in configuration snapshots and sources.

## 0.40.0

- Declare which operations are routine without changing the encoding for
  manifests that omit the list. Use the new `subc-config` release line for schema
  hints that tell settings editors whether a change tightens or loosens safety.

## 0.39.10

- Add optional manifest `routine_operations` and its builder method. Decoding
  drops malformed lists; HELLO validation identifies names outside the decoded
  `confirm_operations` list. Document `app_only` as an operator presence refusal
  reason. Manifests without the new field keep their existing wire encoding.

## 0.39.9

- Define the additive channel-0 `presence.request` exchange and its
  `presence-request/v1` catalog capability.

## 0.39.8

- Add optional `body_schema` to manifest event declarations. It describes the
  body served by `events_get` and must be an object of at most 8192 compact JSON
  bytes. Declarations without a schema keep their existing wire encoding.
- Document `confirm_operations` as the routine-only list: operations the
  trusted app may confirm without a prompt. Every guarded operation still
  names itself in `operator.confirm`; unlisted names always prompt.

## 0.39.7

- Add `target_changed`, a terminal `route.open` refusal when the serving
  target does not match the caller's pin.

## 0.39.6

- Define the `drain-daemon-shutdown/v2` HELLO capability. It adds a
  `module.drain_ready` request from the module after an accepting daemon shutdown
  notice, without changing the existing request or notice encoding.

## 0.39.5

- Define the module-only `daemon_shutdown` drain reason and the
  `drain-daemon-shutdown/v1` HELLO capability. This reason cannot reopen a route.

## 0.39.4

- Name the terminal `operator_carrier_required` and retryable `operator_verification_unavailable` refusals for `route.open`. The wire envelope version is unchanged.

## 0.39.3

- Declare the module's own optional name with `ModuleManifestBuilder::module_name`.
  It follows the same plain-text rules as `display_name` and is omitted when absent.

## 0.39.2

- Declare an optional Lucide icon name with `ModuleManifestBuilder::icon`.
  Older daemons ignore the field; manifests without it keep their wire shape.

## 0.39.1

- Declare management operation titles, groups, and dependencies in optional
  manifest maps with `ModuleManifestBuilder`. Older daemons ignore the new
  fields, and manifests without these declarations keep their wire shape.

## 0.39.0

- Add optional `summary` to the module's `health.check` answer
  (`HealthReport` and `ModuleControlResponse::HealthCheck`): one plain sentence
  for a person, omitted when absent. Add `HealthReport::with_summary` and
  `HEALTH_SUMMARY_MAX_CHARS`. Readers ignore unknown fields, so older daemons
  accept a reply that carries it.

## 0.38.0

- Add the optional HELLO manifest field `hosts_third_party_code`. Only an
  explicit `false` declares that the module does not host third-party code.

## 0.37.12

- Name the `doctor/v1` manifest capability for modules that implement local
  doctor checks.

## 0.37.11

- Add the accepting-drain capability, notice and `module.drain_ready` request and acknowledgement bodies.

## 0.37.10

- Run the pinned published-decoder compatibility test outside the workspace so
  the older decoder cannot override registry dependency selection at packaging.

## 0.37.9

- Define `module.upgrading`, `live-upgrade/v1`, the optional HELLO and HELLO_ACK
  members for reconnecting after an in-place daemon upgrade, and terminal
  `resume_refused`. Upgrade-related `module_reloading` refusals carry
  `detail.reason: "daemon_upgrade"` and retain the pre-send retry guarantee.
- Roll out daemon support before modules opt in. Older peers ignore the optional
  fields; modules only return tokens they received, and only modules that
  declared the capability receive the notice. HELLO and HELLO_ACK bytes are
  unchanged when the new members are absent.
- Rust HELLO and HELLO_ACK struct literals must supply the new optional fields;
  match or ignore `ModuleControlCommand::Upgrading` when handling commands.

## 0.37.8

- Add `CallerAttestation.settings_credentials` (`SettingsCredentials { generation, refs }`):
  the vault references a module's approved settings name, attested on a `route.bind` to
  the vault. Optional and additive; readers that don't know the member ignore it.

## 0.37.7

- Add a route-open refusal predicate that treats boolean `detail.expected_back: false`
  as terminal, even for an otherwise retryable code.

## 0.37.6

- Define the module wire bodies for reading the agent policy trust root and
  proposing a signed rotation, with a pending approval digest in the reply.

## 0.37.5

- Define the shared workspace and project configuration refusal codes.
- Add `scope::SCOPE_FEDERATED_V2_CAPABILITY` (`scope-federated/v2`): a daemon
  that accepts and stamps the 0.37.4 federated members lists it, so a scope
  owner can wait for it before sending them.

## 0.37.4

- Accept optional federated origin principals, stable peer machine ids, portable
  project/root identity pairs, run ids, flow owner agent ids and the `app` peer class. Roll out
  readers first: no sender may emit these members
  until every receiver it reaches runs 0.37.4.
- Add optional typed `root_key` attribution to local scope records and stamps.
  Strict record readers require a daemon upgrade before an owner sends it;
  older stamp readers ignore it. Root keys distinguish `remote` repository names
  from operator `label`s and remain fixed within an epoch, like `project_id`.

## 0.37.3

- Add the optional declaration_pending config.get marker and client-only view
  metadata without changing approved view serialization.

## 0.37.2

- Add the opt-in `peer-build/v1` capability and `RouteBindPeer::peer_build`
  with a builder. Supporting daemons send `production` only for the honoured
  production phone claim from `reserved:callosum`; absent facts are omitted,
  never `null`. The raw `build_class` remains absent from bind identities.

## 0.37.1

- Clarify that `config.review` uses the last approved generation, which the plan
  replaces; it can differ from the generation the module is running. The wire
  shape is unchanged.

## 0.37.0

- **Rust migration:** `RouteCloseReason` adds `AuthorityChanged` and is now
  non-exhaustive. Handle `authority_changed` as reopenable and include a
  wildcard arm in downstream matches. Existing non-exhaustive manifests gain
  optional registration-channel support and provider declarations; builders
  preserve absent fields for older peers.
- Add child-bound registration claims, caller and route-target attestations,
  catalog authority metadata and negotiated close-reason declarations.
  Discovery metadata is not authorization evidence; unknown authority values
  must not be treated as verified spawn authority.
- Add opt-in `config.review`, `config.declare`, `config.get`,
  `config.applied` and `config.changed` bodies, plus immutable `consent/v1`
  approval cards. The approved store tracks active and pending delivery
  separately; unknown decisions never approve and unknown results never ACK.
- The gate ships with the stamp off and unstamped installs behave as before.
  Stamped operation requires explicit capability adoption, approved program and
  configuration inputs, and private child registration; script entry points are
  refused while stamped. Rollback uses retained inputs but rechecks changed
  programs. Legacy exhaustive control request enums are unchanged.
- Expose the new subc-config 0.1 schema, digest, approval and generation types.
  Adopt their validation and redaction helpers rather than inventing a separate
  approval or canonicalization format.

## 0.36.3

- Add `catalog.update_role_declarations` module control request and ACK bodies. Expose the shared role-declaration validator for strict live updates while retaining lenient HELLO decoding.

## 0.36.2

- Add typed route.authorize scope/expected/reply bodies and route-authorize/v1, plus terminal federated_stamp_required and route_authorize_not_permitted codes.
- Add epoch-fixed FederatedAttributes.stamp_required (omitted when false) and bounded operation_deferral manifest metadata, dropped whole when invalid.

## 0.36.1

- Add optional display-only `agent_name` on agent, run and worker remote claims, and `flow_name` on flow claims, with builders preserving existing constructors. Names follow `peer_name`'s 1–80 Unicode scalar plain-text rule; decoding drops invalid names without rejecting the claim. Absent names are omitted, never serialized as null.
- Add `RemoteClaim::same_identity` and `FederatedAttributes::same_identity` for comparisons excluding only remote display names. Structural equality still detects display changes.

## 0.36.0

- Add federated scope kinds, typed paired-peer attributes and strict remote claims, shared validation, and the `scope-federated/v1` capability. Non-federated attributes omit the new member.
- Add terminal `target_federated_unsupported` plus `scope_federated_unsupported` and `scope_federated_changed`.
- Add `catalog_update_frozen_capability`; make every `RemoteClaim` struct-like variant non-exhaustive with public constructors. Use the constructors instead of variant literals and include `..` in field patterns.
- **Breaking Rust API:** `ScopeKind` adds `Federated` and is now non-exhaustive. Add a wildcard arm to every `ScopeKind` match when adopting this version. New peer-class and remote-claim enums are non-exhaustive from their first release.

## 0.35.0

- Name capacity, closed-queue and duplicate-correlation agent declaration refusals and expose their operation-specific retry classification without changing route-open retry policy.

- Add the supervised supervisor.agent_commands module request with epoch-millisecond process identities and optional reap totals. The new request variant and non-exhaustive request enum require a breaking minor release; unknown module requests can be handled without exhaustive downstream matches in future releases.

## 0.34.5

- Add optional `ModuleManifest::display_name`, a fallible builder setter, and shared display-name validation for trimmed, bounded plain text. The manifest remains non-exhaustive and unknown top-level fields remain lenient.

## 0.34.4

- Add `route_busy`, its credit snapshot detail and the trusted same-route retry predicate. Pin route-open, route-death and same-route decisions in the shared golden tables.

## 0.34.3

- Add `error_codes::BIND_BUSY` (`bind_busy`), classified retryable by
  `is_retryable_route_open`. A target module answers it from its own bind when
  the state the route would work on is temporarily in use, for example while
  a read or write is still running on the route's project folder. Nothing was
  sent on the route, so a caller may re-open within its own deadline. Optional
  `detail.reason` and `detail.retry_after_ms` give the cause and an estimate
  of when to retry. The golden `decision_tables.json` gains the row.
- Rollout: a module should send it only after its callers run this release or
  `@cortexkit/subc-client` 0.23.1. Nothing checks that, and an older caller
  treats any unknown code as terminal.

## 0.34.2

- Add an optional `schema_pin` to `CallOrigin`, with `with_schema_pin` and
  the field name `ORIGIN_SCHEMA_PIN_FIELD` (`origin.schema_pin`). A module
  that relays a call can now pass on the pin the original caller recorded, so
  a provider keying its own records on the original call can report that pin.
  It is checked with the shared opaque-field rule, omitted when absent, and,
  like the rest of the origin, a claim, never authority. Bodies without it
  keep their exact bytes.

## 0.34.1

- Add `error_codes::SESSION_ADDRESS_UNAVAILABLE` and make it retryable in
  `is_retryable_route_open`. A target module answers it from its own bind
  while it can't yet resolve a session's state, so nothing was sent and a
  re-open within the caller's deadline can succeed. The golden
  `decision_tables.json` gains the row.

## 0.34.0

- Breaking: remove `project_root` and `project_id` from `BindIdentity`. Migrate to `BindIdentity::new(harness, session)`. For project-free openers, project attribution comes from the admitted session scope's `workdir` and optional `project_id`; without those fields there is no project attribution. During migration, daemon 0.39 also accepts legacy opener project fields and prefers the legacy root for internal root attribution and compatibility binds. Decoding still ignores unknown legacy fields.
- Add `scope::BIND_NO_PROJECT_CAPABILITY` (`bind-no-project/v1`). Targets declare it themselves once they no longer read project fields from bind identities.

## 0.33.6

- Documentation only: an event declaration's `headers` name the headers a notice may carry. A notice omits a header it has no value for and never sends one empty or invented, so a filter on that header does not match it. Nothing on the wire changes.

## 0.33.5

- Add optional `session::OperatorConfirmRequest::{kind, operation}` with `with_kind` and `with_operation`, and the open string enum `session::OperatorConfirmKind` (`operation`, `enrollment`, or a preserved `Unknown(String)`). An unknown kind decodes rather than refusing the request. Only `operation`, with an `operation` the asking module lists in `confirm_operations`, can be answered without a prompt; `enrollment`, an absent kind and any unknown kind prompt. `OperatorConfirmRequest::new` sets neither, so existing request bytes are unchanged.
- Add the optional `ModuleManifest::confirm_operations` list and builder method, `MAX_CONFIRM_OPERATIONS` (256), `ConfirmOperationsError`, `ModuleManifest::validate_confirm_operations`, and `validate_hello_confirm_operations`: the management operations the module guards with `operator.confirm`. Each name must be a management operation of the same manifest, with no duplicates and at most 256 names; unlike `flow_operations` it needs no capability. An invalid list is dropped whole when decoding, without refusing the manifest. Absence means unknown and keeps existing manifest bytes.
- Add optional `BindIdentity::build_class` and `BUILD_CLASS_PRODUCTION` (`production`): an opener's claim about its build on `route.open`, honoured by the daemon only from `reserved:callosum` and only with that exact value, and never relayed on `route.bind`. Absent is omitted, and older readers drop the key.
- Add the `peer` module: `OBSERVED_PEER_CAPABILITY` (`observed-peer/v1`), `OPERATOR_APP_CAPABILITY` (`operator-app/v1`), `ObservedPeer` (`{"status":"observed","uid":n}` or `"sid"`, with optional `exe` and `signing_id`, or `{"status":"unobserved"}`), `ObservedPeerStatus` (open, with a preserved `Unknown(String)`), `OperatorApp` (`{"app":"<id>","pid":n}`), `RouteBindPeer` and `encode_route_bind`. The two `route.bind` keys `observed_peer` and `operator_app` live outside the exhaustive `ModuleControlRequest::RouteBind` variant, so no construction site changes: a daemon encodes a bind with `encode_route_bind`, which appends them after the bind's own keys and gives exactly the old bytes when both are absent, and a module decodes the same body as `RouteBindPeer`. Each key is sent only to a target declaring its capability.

## 0.33.4

- Add the optional `ModuleManifest::flow_operations` list and builder method, `MAX_FLOW_OPERATIONS` (256), `FlowOperationsError`, `ModuleManifest::validate_flow_operations`, and `validate_hello_flow_operations`. A present list names the management operations the module serves to a flow-scoped call; an empty list admits none; absence means unknown, never none. It is meaningful only beside `flow-scopes/v1` or `call-modes/v1` in `capabilities.provides`. A list declared without either capability, naming an operation the manifest does not declare, repeating a name, holding more than 256 names, or not an array of strings is dropped whole when decoding, without refusing the manifest. Absence keeps existing manifest bytes, and older decoders drop the unknown key. `ManagementOperation` is unchanged.

## 0.33.3

- Add `scope::WORKER_RUNS_CAPABILITY` (`worker-runs/v1`). A *worker run* is a run scope with `run_id` and `on_behalf_of_agent` but no `agent_id`: a codemode run that works for an agent without that agent's authority. Declaring the capability promises the provider handles such a codemode bind as attribution only and never acts as, consents for, or hands out per-agent handles of the attributed agent. Docs for `ScopeAttributes::{on_behalf_of_agent, run_id}` and `SCOPE_RUN_ID_WITHOUT_AGENT` now describe the rule that a record with `run_id` carries exactly one of `agent_id` or `on_behalf_of_agent`. Additive; no wire type changes.

## 0.33.2

- Add optional `ScopeAttributes::{flow_version, flow_code_hash, flow_install_id}`, their `with_*` builders and validators, `FLOW_IDENTITY_SCOPES_CAPABILITY` (`flow-identity-scopes/v1`), and `SCOPE_FLOW_IDENTITY_CHANGED` (`scope_flow_identity_changed`). Installed identity is all-or-none with `flow_id`, authority-owner controlled, and epoch-fixed. Unset fields preserve legacy wire bytes; strict readers must declare the capability before receiving the new attributes.

## 0.33.1

- Add the empty-omitted `ModuleManifest::role_declarations` map and builder method for opaque per-role JSON objects. Keys use capability-name grammar and the complete compact map is bounded by `MAX_ROLE_DECLARATIONS_BYTES` (16,384). Invalid maps are dropped whole without refusing HELLO; the daemon relays valid maps through `catalog.list` without interpreting role-owned schemas. Older daemons silently drop the field.

## 0.33.0

- **Breaking for Rust struct literals.** `ToolCallRequest` gains `output_refs: Option<OutputRefs>`, the llm-runner's output-refs descriptor: which stored set of tool-output snapshots an agent's references resolved to, so a provider can read them back from the runner. It is a top-level member beside the arguments, so the model cannot write it; a runner attaches it only to a call whose provider declares `output_refs: true`. The struct stays exhaustive, so every module that builds one with a literal must decide what to send (`ToolCallRequest::new` sets `None`). The member is omitted when `None`, so every request without it keeps its exact bytes, and the struct still accepts unknown members, so providers on 0.32 ignore it.
- New `OutputRefs`, carried opaquely: the descriptor's schema belongs to the llm-runner contract (`cortexkit-role-llm-runner` in the commons repository), and providers decode it with that crate's type. This crate checks only that it is a JSON object whose compact encoding is at most `MAX_OUTPUT_REFS_BYTES` (4,096) bytes, in `OutputRefs::new` and when decoding; refusals are `OutputRefsError` naming `OUTPUT_REFS_FIELD` (`output_refs`). The daemon never reads it.

## 0.32.12

- Add `framed_body::{encode, decode, FramedBodyError, MAX_FRAMED_HEAD_BYTES, MAX_DECLARED_PAYLOAD_BYTES}` for a bounded JSON object head and unchanged raw payload, with shared Rust/Swift vectors.
- Add the optional, empty-omitted `ModuleManifest::operation_payload` map and builder method, `OperationPayload::{new, max_bytes}`, `OperationPayloadError`, and `ModuleManifest::validate_operation_payload`. Declarations must name unary management operations and allow 1 through 8 MiB. `ManagementOperation` remains unchanged and source-compatible.

## 0.32.11

- Add optional epoch-fixed `ScopeRecord` and `ScopeStamp` workdir/project_id fields and builders, project-id validation, `scope-workdir/v1`, and named workdir/project refusals. Absent fields preserve existing JSON bytes.

## 0.32.10

- Add optional `ModuleManifest.rich_ui` and `RichUiDescriptor`, with bounded schema, digest, byte-size and chunk-count validation inputs. The field is omitted when absent, preserving existing manifest bytes; the daemon validates its shape at HELLO and relays it opaquely through `catalog.list`.

## 0.32.9

- Add `MAX_DELIVERED_FRAME_LEN` (4,194,304 bytes, the 21-byte header included): the largest frame the daemon delivers from a module to a client, whether a reply, stream frame, error, reverse request or push. A larger module frame is never forwarded: a reply, stream frame or error ends its request with `frame_too_large`, a reverse request is answered with an error to the module, and an unsolicited push closes the client connection. Client-to-module requests are still bounded only by `MAX_FRAME_BODY_LEN`. The value is published in `tests/golden/protocol_constants.json` as `max_delivered_frame_len` for the TypeScript and Swift clients to compare against.

## 0.32.8

- Add the daemon `scope-served-by/v1` capability constant; existing exhaustive control enums remain unchanged.

## 0.32.7

- Match `cortexkit-bus-naming` 0.2.6's event-name grammar in manifest validation: event names contain one to four non-empty dot-separated tokens, each 1–63 bytes and starting with a lowercase letter or digit; version-shaped levels (`v` followed by digits) are reserved. Modules must not declare dotted events until the running daemon carries this release; older daemons refuse dotted names at HELLO.

## 0.32.6

- Add optional `ScopeAttributes.on_behalf_of_agent` and its builder: attribution only, never authority or `agent_id`. Authority owners may set it using the agent token rule, but not alongside `agent_id`, `delegates`, `flow_id` or `run_id`. Changes rotate the content version and close routes. The daemon advertises `scope::SCOPE_ON_BEHALF_OF_CAPABILITY` (`scope-on-behalf-of/v1`) and includes the field in bind stamps only for targets declaring it, and in describe replies only for callers declaring it.

## 0.32.5

- Add `ModuleManifest.operation_delivery` and its builder setter: a map from management operation names to open `OperationDelivery` strings. Empty maps are omitted, preserving existing manifest bytes. `OperationDelivery::WATCH` and `is_watch()` recognize exactly `"watch"`; unknown strings round-trip without becoming subscribable.
- `ModuleManifest::is_watch_operation` requires both watch delivery and a declared management operation of kind `query`. Missing or non-query names are not watches and do not refuse HELLO. Malformed delivery maps (including any non-string value) are dropped as a whole without rejecting the manifest. Older daemons silently drop the new field, so discovery requires a daemon built against this protocol revision.

## 0.32.4

- Add terminal `error_codes::FRAME_TOO_LARGE` (`frame_too_large`) for a module reply whose header plus body exceeds the client connection's egress budget. It does not mark the established route dead: Rust and TypeScript SDKs return the request error without reopening or retrying; Swift already throws on route ERRORs without retrying. Retrying the same request could repeat module side effects and produce the same oversized reply. No envelope or protocol-version change.

## 0.32.3

- Add `manifest::CAP_SCOPE_BIND_PROOF_V2` (`scope-bind-proof/v2`): bind proofs are required only from non-attested openers; reserved modules are exempt. Owners relying on reserved modules opening without proofs should set hashes only after discovering v2. The daemon continues advertising v1.

## 0.32.2

- Add optional `ScopeRecord.replace_only_if_idle` and `ScopeSelector.hold_presence`, with builder setters and false omitted from wire bytes. Both types remain non-exhaustive. Add `manifest::CAP_SCOPE_REPLACE_IF_IDLE_V1` (`scope-replace-if-idle/v1`) covering atomic idle-only rotation and connection-held presence; send these fields only after capability discovery. Add terminal `SCOPE_EPOCH_IN_USE` (`scope_epoch_in_use`) for per-record conditional replacement refusal.

## 0.32.1

- Add `manifest::CAP_SCOPE_BIND_PROOF_V1` (`scope-bind-proof/v1`). A daemon advertising it stores scope bind-proof hashes and enforces proofs on scoped route opens; owners set `bind_proof_sha256` only when their connected daemon advertises it.

## 0.32.0

- **Breaking.** Add optional `ScopeSelector.bind_proof` and `ScopeRecord.bind_proof_sha256`. Selectors are non-exhaustive: use `ScopeSelector::new` and `with_bind_proof`. Validate hashes as 64 lowercase hexadecimal characters. Add terminal `scope_bind_proof_required` and `scope_bind_proof_mismatch` codes. Proofs are redacted in Debug/Display; unset fields preserve existing wire bytes.

## 0.31.0

- **Breaking.** Add `call_mode::CallMode` (`classic`, `codemode`, `flow`, or a preserved `Unknown(String)`), `CALL_MODES_CAPABILITY` (`call-modes/v1`), and `derive_call_mode`. Providers must refuse unknown modes. Declare the capability only when reading the mode on every bind and handling all three known modes.
- **Breaking.** `ModuleControlRequest::RouteBind` gains `call_mode: Option<CallMode>`. Rust constructors must supply it; wire readers receiving an absent field must derive the mode from the bind's scope, not always choose classic. Daemons send it only to targets declaring `call-modes/v1`, including on classic routes.
- **Breaking.** `ScopeStamp` gains `expires_at_ms: Option<u64>` and becomes `#[non_exhaustive]`: replace struct literals with `ScopeStamp::new` and the `with_*` setters. The deadline is absolute Unix wall-clock milliseconds and fixed per epoch. Both new wire fields are omitted when absent, so binds to older providers keep their existing shape.
- Run scope records may now delegate. `scope_run_id_delegates` remains a stable code for older peers, but validation no longer emits it. To migrate providers to `call-modes/v1`, this release keeps the legacy run and flow capabilities working: non-delegating run scopes can bind to `agent-run-scopes/v1` or `call-modes/v1` targets, while delegating run scopes require `call-modes/v1`. Flow scopes can bind to `flow-scopes/v1` or `call-modes/v1` targets. Unsupported targets retain the terminal `target_agent_run_unsupported` and `target_flow_unsupported` refusals.

## 0.30.2

- Recognize `pipe` as a launch-nonce provenance source for Windows named-pipe readers while preserving unknown-source compatibility.

## 0.30.1

- Add `manifest::CAP_CATALOG_EVENTS_V1` (`catalog-events/v1`), the `server.describe` capability a daemon advertises when `catalog.list` carries modules' declared `events`.

## 0.30.0

- **Breaking.** `ScopeRecord` gains `expires_at_ms: Option<u64>`, an absolute Unix wall-clock deadline in milliseconds that the daemon enforces itself: at the deadline the scope ends as if its owner had removed it, routes under it close with `scope_ended`, and that ref at that epoch can never return (`scope_expired`). The deadline is fixed for the epoch (`scope_expiry_immutable`) and at most `MAX_SCOPE_EXPIRY_AHEAD_MS` (24 hours) ahead (`scope_expiry_too_far`).
- **Breaking.** `ScopeAttributes` gains `run_id`, marking a scope as one agent run. It requires `agent_id` and refuses `flow_id` and `delegates` (`scope_run_id_without_agent`, `scope_run_id_with_flow_id`, `scope_run_id_delegates`). A route under such a scope binds only to a target that declares `AGENT_RUN_SCOPES_CAPABILITY` (`agent-run-scopes/v1`); otherwise route.open is refused with the terminal `target_agent_run_unsupported`.
- **Breaking.** New `scope.apply` module control operation (`ScopeApply` request and response variants, `ScopeEnd`, `ScopeEndOutcome`, `ScopeEndResult`): add or end individual scopes without resending the owner's whole set. It shares `scope.sync`'s generation, and needs one accepted full `scope.sync` per daemon incarnation first (`scope_sync_required`).
- `ScopeRecord`, `ScopeAttributes`, `ScopeCarrier`, `ScopeParent`, `ScopeEnd` and `ScopeEndResult` are `#[non_exhaustive]`; build them with `new` and the `with_*` setters, so later fields are not breaking. Wire bytes of existing records are unchanged.

## 0.29.4

- Add standalone, `#[non_exhaustive]` `session::OperatorConfirmRequest` and `session::OperatorConfirmReply` bodies for the module-to-daemon `operator.confirm` control operation, with constructors. The request carries the summary and the caller's route channel/epoch on the module connection; the successful reply carries `outcome: "confirmed"`. Refusals use the new `operator_declined`, `operator_presence_unavailable`, `operator_summary_invalid` and `operator_request_not_permitted` error codes. All four are terminal in the route-open retry predicate but are not route-open refusals, so the route-open decision table is unchanged. Additive: neither existing module-control enum changes, and no consumer code change is needed.

## 0.29.3

- Add optional `ModuleManifest.events: Option<Vec<EventDeclaration>>` and its builder setter. `EventDeclaration` is non-exhaustive, constructor-built, and declares a name, version, filter headers and optional consent-card summary. An absent block means undeclared; an empty list affirms no events. Existing manifests keep their wire bytes.
- Validate names against the `cortexkit-bus-naming` 0.2.0 event token rule, positive u32 versions, unique (name, version) pairs, bounded unique headers, and bounded control-free summaries. HELLO refusals name the malformed field. Headers are filter hints, never authority; the bus transports a notice and the publisher serves its body.
- Declarations are validated and retained by the new daemon but **not yet served** by `catalog.list`, `server.describe`, or `ck catalog`. Serving them needs a field in subc-control's `CatalogEntry`, which is exhaustive, so it waits for a breaking subc-control release; emitting the field on the wire without the type would leave every Rust reader silently dropping it. Readers come first: older daemons silently drop `events`, and publishers must not rely on declaration discovery before the serving daemon release is deployed.

## 0.29.2

- `CallOrigin` gains an optional `message_position: { message_id, index }`, where the call sits among the tool calls of one model message (0-based, in the order the model wrote them). A host may run one message's calls concurrently, so a provider that must follow the model's order reads it to sequence them. Absent means unknown. The id and the index travel together: a position missing either one does not decode. `validate_call_origin` also refuses a message id that breaks the call-key rule (empty, over 256 bytes, or outside printable non-space ASCII), naming the field `origin.message_position.message_id` (`ORIGIN_MESSAGE_ID_FIELD`) for the provider's `invalid_request` reply. Additive: `CallOrigin` is `#[non_exhaustive]`, an origin without a position keeps its existing bytes, and readers that predate it ignore the member.

## 0.29.1

- Add `scope::FLOW_SCOPES_CAPABILITY` (`flow-scopes/v1`). A module that declares it in `capabilities.provides` promises to recognise a scope carrying `flow_id` and to apply flow behaviour, never owner-agent behaviour. Add the terminal route-open code `target_flow_unsupported`; the shared retry predicate and the golden decision table classify it as terminal. Additive: no existing type changes.

## 0.29.0

- Breaking for Rust struct literals: `ToolCallRequest` gains optional `preset`, and `ScopeAttributes` gains optional `flow_id`. Both are omitted when absent, leaving existing absent-field wire bytes unchanged; `ScopeAttributes` still refuses unknown fields.
- `validate_preset` checks 1–64 characters of `[a-z0-9_-]` and names `preset` for a provider's `invalid_request` reply. When a call carries no preset, the provider must apply a policy it chose explicitly; it must not fall back to its most permissive preset (the one offering the most tools). A preset the provider does not serve is refused, with the preset named in the refusal, never replaced by another.
- `flow_id` identifies the scope's flow, needs no agent or delegation, and is set only by an authority owner and stamped verbatim. `validate_flow_id` shares the 1–256 printable non-space ASCII token rule with call keys and schema pins. Same-epoch changes bump the content version and drain scoped routes with `scope_delegation_changed`, like `agent_id` changes.

## 0.28.1

- Refuse unknown fields inside scope principals, including parent owners, child owners, carriers, and selectors, as required for authority-bearing scope input. Principal decoding outside scopes remains forward-compatible.

## 0.28.0 — 2026-10-01

- Breaking: `ToolCallRequest` gains `origin: Option<CallOrigin>`, so a struct literal must now set it (`ToolCallRequest::new` sets `None`). The member is omitted on the wire when `None` and decodes as `None` when absent, so bodies without it are unchanged in both directions.
- New `CallOrigin { carrier: Principal, call_key: String }` (`#[non_exhaustive]`, built with `CallOrigin::new`): the caller behind a relayed call, with `carrier` in the same tagged form the daemon stamps on a route. It is for attribution only; a provider must never grant or refuse anything because of it.
- New `validate_call_origin`, which checks `origin.call_key` with the existing call-key bounds and reports `ORIGIN_CALL_KEY_FIELD` (`origin.call_key`) as the error's field. Every `Principal` is accepted as the carrier.
- Breaking: `ModuleControlRequest::RouteBind` gains `role_versions: Option<BTreeMap<String, String>>`, beside `consumer_capabilities`: the provider-role versions the consumer declared on its `route.open` (`{"tool-provider": "v1"}`), forwarded by the daemon unchanged. Like `consumer_capabilities` it is an unverified declaration that grants nothing. Omitted on the wire when `None`; absent decodes as `None`. It is not on `BindIdentity`.
- New `session::validate_role_versions`, the shared check the daemon applies and a consumer can run first: at most `MAX_ROLE_VERSIONS` (8) entries, each role name matching `^[a-z0-9]+(-[a-z0-9]+)*$` in at most `MAX_ROLE_NAME_LEN` (64) bytes, each version matching `^v[1-9][0-9]*$`. It returns a `#[non_exhaustive]` `RoleVersionsError` whose `field()` is `ROLE_VERSIONS_FIELD` (`role_versions`).
- New `scope::CAP_ROUTE_ROLE_VERSIONS_V1` (`route-role-versions/v1`), the capability a daemon advertises when it checks and forwards `role_versions`. An older daemon drops the field silently.
- New `error_codes::INVALID_REQUEST` (`invalid_request`), terminal: a malformed request field, named in `detail.field`. The `decision_tables.json` golden lists it as terminal.
