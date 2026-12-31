# Feature-based config and setup wizard: historical spec

This specification describes work started at AFT 0.57.2. Its setup and build
instructions do not apply to current AFT. See [settings](../../docs/settings.md)
and the [contributor guide](../../CONTRIBUTING.md) for current behavior.
Folded spec from campaign ct_00000000-0000-4018-98d8-c19acf5d2ef8 (2026-09-23), with the owner's chair rulings applied. Slice 1 evidence lives beside this file.

## Intent

At the branch point, a default install omitted some features. The recommended
surface left out call graph, and settings for the search indexes affected
which search tools appeared. The proposal replaced surface levels with
`disabled_tools` and gave each index its own setting. It called for a setup
wizard and a feature list that `ck setup` could reuse.

## Constraints

### Fixed scope and registration

- Delete `tool_surface`, `hoist_builtin_tools` and `RawToolSurface`; there are no surface levels. Host tools register as `read`, `write`, `edit`, `apply_patch`, `grep`, `glob`, `bash`, or not at all. Remove duplicate prefixed registrations.
- A tool registers exactly when its canonical name is absent from resolved `disabled_tools`. Index state, backend presence and capability settings never remove registration. Rust `aft_search_registered` and its documentation denote registration only, independent of indexes and backend presence.
- Footer generation receives an engine-internal `SearchLaneReadiness { trigram: boolean, semantic: boolean }` parameter named `search_lane_readiness`, computed from current engine index status: a lane is true only when ready; unobserved lanes are false. This is a runtime function parameter, never plugin-supplied configuration. Footer call sites obtain it from the engine status provider; plugins obtain readiness only in the existing runtime status payload. Exclude this carrier and lane fields from config schemas, generated config artifacts, resolved configuration and parity snapshots. Recommend `aft_search` only when registered and at least one lane is ready; otherwise name `grep`.
- Absent user-base `disabled_tools` defaults to `["aft_move","aft_delete"]`, subject to explicit legacy-surface migration below. An explicit list replaces the default: `[]` enables both; `["aft_search"]` disables only search. No new tool-enable key is introduced.
- Preserve raw list presence per tier/harness block as `string[] | undefined` in TS and `Option<Vec<String>>` in Rust through translation, merging and wire handling. Apply the absent-base default exactly once at user-base resolution, before merging. A resolved sender always supplies the resulting list, including `[]`; merging and serialization must not drop empty lists. Do not reapply defaults after merging.
- Engine configure is a resolved-config protocol, not a raw user-config loader. Before deserializing into any defaulted engine structure, validate that `disabled_tools`, `indexes`, and each of `indexes.trigram`, `indexes.semantic`, `indexes.callgraph` are present with their canonical types. Missing fields reject with `invalid_resolved_config:missing:<path>`; wrong types reject with `invalid_resolved_config:type:<path>`. Report the missing container rather than its children when the container is absent; report multiple errors in sorted path order. Reject the entire candidate before publication or index work; retain last-good state on reload. In particular, absent disables must never become an implicit `[]`, and missing index leaves must never acquire historical defaults. Raw file parsing still permits omission under the user-base rules.
- Inventoried bash companions are independently registered by name. Disabling the `bash` tool does not unregister companions. Missing runtime prerequisites return named unavailable results.
- Preserve semantic backend, LSP, formatter, sandbox, bash sub-features, inspect and backup runtime settings. `backup.enabled:false`, `inspect.enabled:false` and a false bash runtime gate cease to be canonical registration predicates; calls requiring them report `backup_disabled`, `inspect_disabled` or `bash_disabled`. Missing semantic backend affects only that lane. Legacy top-level `enabled:false` migrates to explicit disables; no whole-plugin registration exception survives.
- The canonical bash runtime gate is `bash.enabled:boolean`, default true, represented by Rust `BashConfig.enabled: bool` and the Zod bash-object `enabled` leaf. Continue accepting the existing raw `bash:true|false|{...}` forms: booleans normalize to that enabled value, an object without `enabled` defaults true, and resolved config/wire serialize an object containing `enabled` and the existing normalized sub-features. All bash-execution operations, including independently registered companions, check this resolved gate and return `bash_disabled` when false; disabling only the tool name `bash` does not turn the runtime gate off. During the migration window, raw `bash:false` or explicit `bash.enabled:false` also generates the frozen historical bash-gate disable set. After the window both remain accepted runtime-only settings. Slice 1 freezes the exact historical generated names, including any affected companions; runtime blocking does not enlarge that registration set.
- On all four registration adapters (OpenCode V1, OpenCode V2, Pi, OMP), requested `edit_mode:"hashline"` is effective only when both canonical read and edit survive resolved disables. Otherwise emit exactly one configure-time warning per load operation: `hashline_read_disabled` or `hashline_edit_disabled`, with read taking precedence. Use `configure_warnings_delivery` with adapter-log fallback, or CLI stderr. Surviving slots use ordinary non-hashline behavior. Do not unregister another tool or override a disable; this is neither a per-call error nor a new catalog row.
- Unknown disabled names remain inert and preserved. Each plugin/CLI load operation emits one aggregated `unknown_disabled_tools` warning listing distinct unknown names in sorted order through the notice channels below; it is not persistently suppressed. Setup load/write is one operation and must not duplicate it. Known names come from the complete canonical inventory, not the enabled subset.

### Slice 1: repository evidence

Dispatch the inventory/evidence slice first, without another prose approval round. Completion means committing the following artifacts and executable checks; every implementation slice depends on them. These deliverables are not prerequisites to dispatching slice 1.

| Committed path | Required content |
| --- | --- |
| `spec/feature-config/inventory.md` | Complete pre-change inventory and literal canonical sets for every surface/hoist/gate combination on OpenCode V1/V2, Pi and OMP, including companions, URL/web/LSP tools and hashline/config-dependent variants. No guessed members or “+ companions”. Include loaded legacy config paths, project-discovery boundaries, exact historical bash-gate disables and raw-to-resolved carrier mapping. |
| `spec/feature-config/harnesses.json` | Literal accepted harness selector values from the Rust `Harness` enum and adapter registry, plus their mapping to registration adapters. Four registration adapters do not imply four harness IDs; V1/V2 are registration shapes, not independently invented selectors. |
| `spec/feature-config/consumer-responses.json` | Literal off/building/unavailable/partially-ready response contracts and fixtures for every consumer below: fields, nesting, nullable versus omitted causes and coexistence with ordinary results. Establish the target contract where current responses must change. Runtime/schema equality tests consume these shared fixtures; adapters may not invent separate payloads. |
| `spec/feature-config/catalog.json` | Ordered `(id,kind,group,order,binding,prerequisites)` tuples and exclusions, including every companion. |
| `spec/feature-config/parity-baseline.json` | IDs and count of all pre-change parity fixture cases in `crates/aft/tests/integration/config_parity_test.rs`, with evidence revision. |
| `spec/feature-config/check-parity-baseline.mjs` | Executable fixture-inventory guard, run as `node spec/feature-config/check-parity-baseline.mjs`. Fail if any baseline fixture ID is absent or the case count falls below the baseline. This is a fixture-coverage invariant, not a code-coverage percentage. |
| `spec/feature-config/migration-policy.json` | Concrete translation-policy versions and authoritative metadata provenance; exclude the separately translated GitHub aliases. |

Retain every baseline parity case without deletion; update its expected canonical output where this design changes behavior. The seven historical prefixed aliases, including `aft_glob`, are settled. Later assertions reference these committed paths and fixture IDs. Normal code review applies to implementation; no additional prose approval gates the evidence slice or its dispatch.

### Index configuration and operation

| Canonical path | Type | Default | Legacy input |
| --- | --- | --- | --- |
| `indexes.trigram` | boolean | true | `search_index`, older `experimental_search_index` |
| `indexes.semantic` | boolean | true | `semantic_search`, older `experimental_semantic_search` |
| `indexes.callgraph` | boolean | true | `callgraph_store` |

Rust resolved `Config` and TS/Zod use `indexes:{trigram:boolean,semantic:boolean,callgraph:boolean}`. Remove resolved `search_index`, `semantic_search`, `callgraph_store`, `tool_surface` and `hoist_builtin_tools`; migrate every engine/adapter read site. Legacy fields remain only in migration inputs. Regenerate parity snapshots with identical Rust/TS key sets and enforce the committed fixture baseline.

These booleans do not replace index root or backend settings. Resolve user base then user active-harness override. AND applicable explicit project base and project harness index values with user resolution: project may turn an index off, never back on. Each enabled index starts independently even if all consumers are disabled.

Semantic defaults on with the local ONNX backend. Resolve config and handle
notices before downloads or index work. Existing files that omit index settings
get the defaults without a rewrite. A one-time notice explains the new default,
possible downloads and CPU cost. It appears only when a config file exists.
An unsupported local platform without another backend reports an unavailable
cause and does not retry the download or build.

Feature status uses `off|building|ready|unavailable`; ready means usable, not that all optional analyses exist. Tools use ready/off for registration, with runtime prerequisites reported separately. Reporting never starts builds. Setup, doctor and consumers share observed states and causes under the status matrix below. An enabled unobserved index reports unavailable with `unavailable_reason:"runtime_not_observed"`; a resolved-off index reports off regardless of backend support or observation. Index absence must never become an empty all-clear.

| Consumer | Off, unavailable or building behavior |
| --- | --- |
| `grep`, `glob` | Existing non-indexed filesystem matching; disclose trigram state, never infer no matches from index absence. |
| `aft_search` | Use ready trigram/semantic lanes and label omitted lanes. With neither ready return `no_search_lanes_enabled` if both configured off, otherwise `search_lanes_unavailable`, with each lane's status/cause. |
| `aft_callgraph` | Refuse with `callgraph_off`, `callgraph_unavailable` or `callgraph_building`, including index status/cause. |
| `aft_inspect` dead-code | Analysis unavailable with callgraph status/cause, never zero findings; other requested analyses continue. |
| `aft_zoom` with `callgraph:true` | Ordinary zoom plus explicitly unavailable callgraph field and index status/cause. |
| Search callgraph enrichment | Results with enrichment explicitly omitted and callgraph status/cause. |

Consumer off/building result codes describe the unavailable analysis, not an index failure cause. Freeze their literal payloads in the shared consumer fixtures. Wherever a feature-status object exposes `reason` and `unavailable_reason`, preserve the independent meanings defined below; do not put failure causes in `reason`.

### Trust and tier resolution

User active-harness disabled additions union with resolved user base; removing a base disable requires editing base. Project base/harness lists only add disables. Protect `aft_safety` and all seven host names from project disables: ignore and log direct or translated attempts. A user disabling a host name leaves its native host slot untouched on every harness. Preserve existing user-only privileged config and sandbox restrictions.

Project legacy `enabled:false` disables only unprotected tools; project `hoist_builtin_tools:false` cannot disable host slots. These are intentional security-preserving deltas. Fix materializes effective intent subject to these protections and reports ignored protected disables.

### Retired-key translation and user auto-migration

Translate each raw tier/harness block before defaults and merging. Explicit canonical values win over legacy inputs in that block; conflicting superseded values warn. Missing keys do not synthesize historical defaults; omitted index settings use new defaults.

- Index precedence: canonical leaf, immediate legacy name, experimental alias. Translate aliases directly and remove all historical forms on successful fix.
- An explicit legacy `tool_surface` counts as a complete base registration choice: its translated disabled set, even empty, replaces absent-base move/delete defaults. Base `tool_surface:"all"` alone resolves to `[]`; recommended/minimal resolve to their literal frozen sets containing move/delete. With no explicit surface, base translation starts with the new move/delete default and unions disables generated by other legacy gates. In non-base blocks no default list is injected. Explicit canonical `disabled_tools`, including `[]`, overrides all generated disables in that block after alias canonicalization. Otherwise union applicable surface and gate sets; `enabled:false` contributes the complete inventory. Fix persists even an empty resulting base list. Subsequent tiers still union disables under trust rules.
- `hoist_builtin_tools:false` generates all seven host names; true generates none. Canonicalize disabled-list aliases according to this complete table on every adapter. These are recognized legacy names, not unknown names.

| Legacy disabled-list name | Canonical name |
| --- | --- |
| `aft_read` | `read` |
| `aft_write` | `write` |
| `aft_edit` | `edit` |
| `aft_apply_patch` | `apply_patch` |
| `aft_grep` | `grep` |
| `aft_glob` | `glob` |
| `aft_bash` | `bash` |

- False `backup.enabled`, `inspect.enabled`, `bash` and `bash.enabled` gates restrict backup creation, diagnostics or bash execution respectively; they do not unregister tools. When no explicit disabled list is present, loading reports `legacy_runtime_gate_runtime_only` and explains how to unregister tools with `disabled_tools`. Retired top-level `enabled:false` translates to disabling every tool, but indexes still build unless their switches are also false.
- GitHub read/write choices default false. After tier resolution and applicable trust restrictions, effective write true implies effective read true, even with read absent or explicitly false. No resolution path may yield effective write true/read false. This is retained behavior, not a release-note compatibility delta.
- `github.enabled:true` alone enables neither read nor write and leaves shim default unchanged. False generates read/write/shim false where canonical leaves are absent. Explicit canonical leaves win, including shim true, an intentional delta from the old master veto; write implication applies after translation. GitHub capabilities do not unregister host tools.

Historical exact-name parity is not required for deleted aliases, changed defaults or stated trust/precedence deltas. Registration uses the frozen inventory.

The shared migration policy identifies when translation was introduced and has no rejection deadline. Since v0.59, retired keys are never refused: every load translates them in memory, with notices, before schema validation and ordinary user/project trust restrictions. Plugins never write AFT project config files at load. They retain automatic legacy user-location relocation; retired-key rewriting remains Rust-only. Only Rust auto-migrates the user file, using the comment-preserving `migrate_config_text` / `doctor --fix` mapping, a backup, a lock and one notice; debug builds refuse to rewrite the account's production config directory unless explicitly opted in. Read-only or write-protected user files remain unchanged and still translate in memory. Ordinary loading never writes the project file.

Translate the following inputs in both tiers and in every embedded harness block:

| Old path or disabled-list value | Replacement token |
| --- | --- |
| `tool_surface`, `hoist_builtin_tools`, `enabled` | `disabled_tools` |
| `search_index`, `experimental_search_index` | `indexes.trigram` |
| `semantic_search`, `experimental_semantic_search` | `indexes.semantic` |
| `callgraph_store` | `indexes.callgraph` |
| `github.enabled` | `github.read,github.write,github.shim` |
| `experimental_lsp_ty` | `experimental.lsp_ty` |
| `experimental_bash_rewrite`, `experimental_bash_compress`, `experimental_bash_background` | `bash.rewrite`, `bash.compress`, `bash.background` |
| `experimental.bash` with feature flags | `bash` |
| `aft_read` | `read` |
| `aft_write` | `write` |
| `aft_edit` | `edit` |
| `aft_apply_patch` | `apply_patch` |
| `aft_grep` | `grep` |
| `aft_glob` | `glob` |
| `aft_bash` | `bash` |

Tool-name rows apply only within disabled lists; path rows apply at every tier/harness block. Retained backup/inspect/bash runtime settings do not reject. For experimental aliases, `experimental.lsp_ty` wins over `experimental_lsp_ty`, and each `experimental.bash.<flag>` wins over `experimental_bash_<flag>` (`rewrite`, `compress`, `background`); then an explicit top-level `bash` wins over the whole experimental bash block. Graduation materializes all three flags with their old opt-in defaults (only literal true enables a flag) and carries reminder tuning fields. Tuning-only experimental bash blocks remain compatibility input; non-object blocks are dropped without inventing a replacement. Translation cannot bypass the current keys' trust rules: projects may only tighten protected user settings.

#### Already-retired GitHub aliases

Ordinary loading translates `gh_read.enabled` to `github.read` and `gh_shim.enabled` to `github.shim`. Precedence is an explicit `github.read` or `github.shim` leaf, then false supplied by `github.enabled:false` for absent leaves, then the older alias; conflicts warn. Remove obsolete enable inputs and empty containers in memory, preserve `gh_shim.binary_path`, then apply write-implies-read and trust rules.

Preserve the supported `gh_shim.binary_path` at its existing path. A `gh_shim` object containing only supported binary configuration is not a retired enable alias and must load successfully. Delete the raw Zod `gh_read` key and `gh_shim.enabled` leaf and their Rust input-schema equivalents; retain the binary-path schema/artifact. Remove the resolved `gh_read: GhReadConfig` carrier and all alias enable state. Canonical capability state resides in `github.read` and `github.shim`; resolved `gh_shim: GhShimConfig`, if retained to carry binary configuration, contains no enable leaf. Migrate engine/adapter reads accordingly; raw and resolved parity tests must not retain hidden alias enable carriers.

Rust user auto-migration and explicit `doctor --fix` repair these aliases with the same mapping, never converting the whole object to a boolean. A project file containing them is left byte-for-byte intact during ordinary loading, with a translation notice.

Invalid current values can still reject a candidate; retired names alone cannot. Reload retains the last-good config/registrations when validation fails. Setup and reconfigure use the same in-memory translation and current-key trust rules.

The move to shared CortexKit config paths shipped in v0.40.0. Legacy user sources are `$OPENCODE_CONFIG_DIR/aft.jsonc` or `aft.json` when that override is nonempty, otherwise `${XDG_CONFIG_HOME:-~/.config}/opencode/aft.jsonc` or `aft.json`, plus `~/.pi/agent/aft.jsonc` or `aft.json`. The existing TypeScript migration retains active-harness selection, locking, canonical-target precedence, differing-source preservation and moved markers; only its user scope runs automatically. Porting that reconciliation policy into Rust is outside this change.

When `<project>/.cortexkit/aft.jsonc` is absent, Rust and TypeScript read legacy `<project>/.opencode/aft.jsonc` or `aft.json`, or `<project>/.pi/aft.jsonc` or `aft.json`, in place as the project tier. An existing canonical file is authoritative even if invalid or unreadable. The active OpenCode/Pi harness's candidates come first, then the other harness's; each group prefers `.jsonc` to `.json`. Other modes use OpenCode before Pi. No files are merged, moved, created or rewritten by this fallback. Loading emits a one-line notice naming the shared location and `aft doctor --fix`; users move committed files themselves.

#### Fix target scope

Explicit fix targets the existing user file `~/.config/cortexkit/aft.jsonc` and the selected project config from the command's working directory (shared `<project>/.cortexkit/aft.jsonc`, or a legacy project file when the shared file is absent) if present. Do not sweep unrelated directories or fix inactive files. With no project file, only the user file is eligible. Embedded harness blocks in an eligible file are all repaired, not just the active block. This explicit command is distinct from load-time user auto-migration, while user legacy-location relocation remains automatic and project legacy files are read in place.

Rewrite only eligible files requiring migration; do not create or rewrite an unaffected user file when only project input needs repair. Apply project trust protections when materializing project disables. Preserve comments/unrelated keys. Each file writes atomically and clears only its own notice records after successful writing. A multi-target run attempts every eligible repair, reports per-file outcomes, and exits nonzero if any repair fails; successful repairs stand, failed files remain unchanged. This is per-file atomicity, not a cross-file transaction. Setup's user-only write restriction does not apply to fix.

#### Notice identity and delivery

Store notices at `${XDG_STATE_HOME:-~/.local/state}/cortexkit/aft/migration-notices.json`, keyed by canonical config path, policy ID and digest. Use a versioned semantic projection (`notice_projection_v1`), not file bytes: for each base/harness block include supplied legacy paths from the translation inventory, supplied retained runtime-gate values (`backup.enabled`, `inspect.enabled`, `bash`, `bash.enabled`), recognized legacy disabled-list entries, and presence/value of all canonical replacement fields influencing translation. Include each index input (canonical, immediate and experimental) with an explicit absent marker, and whether the user config file is absent. Exclude unrelated settings, comments, formatting and object key order. Preserve raw legacy path identities: equivalent canonicalized forms using different old key names intentionally have different digests. Sort object/block keys and treat disabled lists as sorted unique strings; preserve scalar types/values and presence versus absence. Serialize as canonical compact JSON and hash UTF-8 bytes with SHA-256. Publish shared Rust/TS projection fixtures. Changed projected inputs change identity; irrelevant edits do not. Removal of the last warning condition produces no warning simply because the digest changed. Retired aliases produce translation notices, never rejection errors.

Serialize cross-process load/check/delivery/record updates. Ordinary migration/cost notices warn once for unchanged identity across normal restarts; recurring runtime-gate, unknown-name and hashline warnings follow their per-load rules instead. Changed identity warns again if a notice applies. Plugin delivery uses `configure_warnings_delivery` (`toast|log|chat`), with adapter-log fallback; CLI uses stderr, preserving plan stdout JSON. Persist only after delivery. Read-only config works. Unwritable state warns that suppression cannot persist and continues without config modification. Fix clears records per successfully rewritten file only. No exactly-once guarantee is made across a crash between delivery and persistence.

### Setup and reusable plan contract

The binary owns the catalog. `aft setup --plan` emits `{plan_version:1,features:[]}`. Each feature contains:

- `id:string` (canonical tool name or boolean path), `kind:"tool"|"index"|"capability"|"setting"`, `group:string`, `order:integer`, `label:string`, `description:string`. A `setting` row is a boolean setting of a tool (`bash.compress`, `bash.rewrite`, `bash.background`); its prerequisite is that tool, and while the tool is disabled it is effective off with `reason:"requires bash"`;
- `binding:{path:string,tool_name:string|null}`: tools bind to disabled_tools by name, others to their boolean path;
- `default:boolean`, `configured:boolean`, `source:"default"|"config"`, `proposed:boolean`, `effective:"off"|"building"|"ready"|"unavailable"`, `reason:string|null`;
- `available:boolean`, `unavailable_reason:string|null`, `cost_note:string|null`, `prerequisites:string[]` referencing feature IDs, describing runtime dependencies, never registration gates.

#### Shared derivation and availability matrix

Apply supplied ruling 5.E identically in plan, doctor and exposed consumer feature-status objects. Resolve tiers, trust and capability implications before choosing effective status. `configured` and `source` describe the base-user choice only, not final tier resolution. `reason` explains effective derivation independently of failure; `unavailable_reason` alone gives the unavailable prerequisite/cause. Although the v1 field permits null, catalog rows use these literal derivation strings, including tool rows:

- `"default"` when the effective choice comes from built-in defaults.
- `"configured"` when it comes from explicit accepted configuration, including translated values and applicable user-harness/project overrides. For tools, a present base disable list is a configured membership choice for every known tool; an accepted later disable makes its affected tool configured. For index AND resolution, any accepted explicit false responsible for off makes the derivation configured; otherwise use the winning explicit user value or applicable explicit project value, if any. Ignored protected/project re-enable attempts do not change provenance.
- `"implied by github.write"` when read is on because write is on while independently resolved read would be off. This takes precedence over default/configured, including explicit read false. It is retained even if a runtime prerequisite is unavailable. Independently enabled read retains its own default/configured derivation.

| Feature state | `effective` | `available` | `reason` | `unavailable_reason` |
| --- | --- | --- | --- | --- |
| Resolved-off index/capability | `off` | true | Derivation above | null, regardless of unsupported backend or absent observation |
| Enabled observed index | `ready` or `building` | true | Derivation above | null |
| Enabled unsupported/unobserved index | `unavailable` | false | Derivation above | Named cause, including `runtime_not_observed` |
| Enabled usable capability | `ready` | true | Derivation above | null |
| Enabled blocked capability | `unavailable` | false | Derivation above | Named runtime cause; capabilities never report building |
| Disabled tool | `off` | true | Derivation above | null |
| Registered usable tool | `ready` | true | Derivation above | null |
| Registered runtime-blocked tool | `ready` | false | Derivation above | Named prerequisite cause; registration does not change |

Available for an off feature means no active request is blocked, not a promise that enabling will succeed. A default-on unobserved index therefore has `reason:"default"` and `unavailable_reason:"runtime_not_observed"`; configured-off unsupported semantic has `reason:"configured"` and `unavailable_reason:null`. A write-implied read row with false base read and no blocking prerequisite is exactly `configured:false`, `effective:ready`, `available:true`, `reason:"implied by github.write"`, `unavailable_reason:null`. If a runtime prerequisite is missing, keep that reason and place only the failure cause in `unavailable_reason`, with effective unavailable/available false. Availability failure never overwrites derivation. Effective write must not coexist with effective read off.

IDs/order are stable within v1. Compare emitted tuples with `spec/feature-config/catalog.json`, not independently invented snapshots.

#### Invocation context

Setup in all modes and doctor/reconfigure/fix use cwd as project-discovery origin, applying the loader's existing project-root discovery algorithm; no discovered root means no project tier. Use boundaries and paths frozen in slice 1. Add a shared `--harness <id>` selector accepting exactly the literal values in `spec/feature-config/harnesses.json`. Explicit selector wins over an adapter-supplied invocation context. With neither, use no active-harness override; do not infer one from installed adapters. Every value outside the frozen list fails without writes or plan output. Do not invent separate V1/V2 selector IDs merely because they are separate registration test surfaces. An adapter invoking the binary supplies its harness identifier explicitly or via invocation context. The chosen root/harness applies to effective-state observation and resolution; base configured/source remain independent. Standalone CLI without runtime observation uses `runtime_not_observed`. Test two distinct frozen harness IDs and inside/outside-project invocation on identical base input. Setup writes only base-user choices, never effective project/harness overrides.

Unknown plan versions fail nonzero with `unsupported_setup_plan_version`. For tool rows, absent base disabled_tools yields source default and configured from default membership; any present list, including empty, yields source config for every known tool. Migration-materialized complete base choices count as config. Checkboxes use proposed, normally configured, subject to GitHub implication below.

For default-sourced semantic indexing on unsupported platforms, default/configured true, source default, proposed false and effective unavailable retain `reason:"default"`; only `unavailable_reason` carries the unsupported cause. Explicit saved choices, even unavailable true, retain their proposed values. Untouched interactive save materializes proposed false and explains why without redefining the default.

Keep Search/navigation, Editing, Shell and GitHub groups; separate grep/glob rows. Grouped file/AST rows are presentation only: show mixed selection and preserve individuals unless explicitly toggled. Explain move/rename backup/permissions, symlink-safe delete refusal, and semantic download/CPU costs. The Shell group offers the `bash` tool and its three settings `bash.compress`, `bash.rewrite` and `bash.background` (default on); while `bash` is unchecked the settings read as not applicable and cannot be toggled, and their values are kept. The bash companions (`bash_status`, `bash_write`, `bash_watch`, `bash_kill`) are not rows: setup never writes them to disabled_tools and keeps any existing entry naming them. Bash enabled/host-fallback remain config-only runtime settings. Expose github.read/write default-off choice rows, never github.shim or git.co_author. Checking write checks read; unchecking read unchecks write. Every saved choice is written explicitly: a write choice writes `github.read:true` next to `github.write:true`, and both are written as false when off. Answers that set write true and read false are refused. Preserve an independently explicit read choice unless edited; a hand-written read false with write true still resolves read on, with the `github_write_requires_read` warning, and doctor says so. Partial answers preserve omitted base fields with the same runtime implication.

The 0.x setup and reconfigure commands rendered this plan. Answers accept `{"plan_version":1,"selections":{"<feature-id>":true}}`; missing IDs preserve current base choices, not proposed platform adjustments. Unknown IDs/non-booleans fail without writing. Yes on missing file writes platform-adjusted proposed defaults; on existing file preserves explicit choices and fills missing settings with proposed defaults, including `github.read:true` under an explicit write. Omitted unsupported semantic becomes false with interactive save/yes, but partial answers omitting it preserve omission. Yes and answers are mutually exclusive.

Setup writes only `~/.config/cortexkit/aft.jsonc`, atomically preserving comments/unrelated keys. Do not change harness files beyond existing plugin registration. Write the complete desired base disabled list for known tools plus all unrecognized existing entries verbatim, order-insensitively. Always emit disabled_tools, including literal `[]`; omission restores default disables. Interactive/answers/yes warn once per operation about unknown entries. Canonicalize historical tool aliases under migration policy before preservation; already-retired GitHub inputs instead reject and require fix. Checking move removes only that known name, not unknown entries or tier overrides.

### Cross-language and release obligations

The 0.x release used the same registration for identical resolved config.
The parity test and baseline guard keep the pinned fixtures. Removed keys
stay out of current schemas and resolved settings. Migration references are
allowed. Keep `gh_shim.binary_path` and normalize `bash` to an object. Doctor
reports configured and effective values, source, reason, and unavailable cause.

## Acceptance sketch

- **Slice 1: inventory and evidence.** Dispatch first and commit every artifact named in constraints under `spec/feature-config/`: literal pre-change and canonical registration sets for all surface/hoist/gate combinations on OpenCode V1/V2, Pi and OMP; loaded paths and discovery boundaries; actual harness selector values and adapter mappings; consumer response fixtures; ordered catalog/exclusions; parity fixture IDs/count and executable guard; concrete new migration-policy versions and provenance. No further prose approval gates dispatch. All implementation depends on this slice. Seven historical aliases, including `aft_glob`, are settled. Run `node spec/feature-config/check-parity-baseline.mjs`; missing baseline fixture IDs or a reduced case count fail. This measures fixture coverage, not code-coverage percentage.
- **Defaults, presence and wire validation.** No config and empty object disable exactly move/delete; explicit `[]` enables both; `["aft_search"]` disables only search. Raw presence survives translation and base resolution; empty resolved lists serialize as `[]` through merge, engine wire and parity snapshots. User `[]` plus project `["aft_zoom"]` yields exactly `["aft_zoom"]`, with move/delete enabled. For engine configure, omit `disabled_tools`, `indexes`, and each index leaf in separate tests: assert `invalid_resolved_config:missing:<path>`, no initial publication/index work, and last-good reload retention. Test wrong types with `invalid_resolved_config:type:<path>` and sorted multi-error paths. Missing containers report only the container error. No missing wire field silently acquires file-loader defaults.
- **Registration and wizard.** Every adapter equals the frozen canonical inventory minus resolved disables, including host tools, companions, outline, zoom, search, callgraph, inspect, import, safety, conflicts and both AST-grep tools. Removed aliases are absent. Test wizard enable/reload/rerun for both default-off tools. Known names are determined independently of current enablement.
- **Capabilities and footer.** Cover all index combinations, missing semantic backend, backup/inspect/bash restrictions, GitHub gates and translated master disable. Only disabled_tools controls registration. Both search indexes off leaves enabled search registered, returning `no_search_lanes_enabled`; Rust registration state stays true and footer names grep. Either ready lane names registered search; disabled search or no ready lane names grep. Exercise engine status production and runtime footer parameters; no readiness carrier/lane field appears in configuration schemas, generated artifacts or parity snapshots. Hashline with read/edit both disabled emits exactly one configure-time `hashline_read_disabled`; edit-only disable emits `hashline_edit_disabled`. Assert delivery channel and ordinary behavior of surviving slots without extra unregistration.
- **Bash runtime representation.** Raw absent, true, false and object forms normalize identically in Rust/TS to an object with `bash.enabled`, default true. Preserve sub-features. False raw boolean and explicit false leaf restrict runtime only; registration is controlled exclusively by disabled_tools. Registered bash and every bash-execution companion return `bash_disabled` when the gate is false. Disabling the tool name `bash` alone neither disables the gate nor unregisters companions. No bash runtime-gate wizard row is added.
- **Index lifecycle, consumers and independent reasons.** All three indexes start under supported fresh defaults even with every consumer disabled. Trigram-only search returns lexical/exact results and labels semantic off. Compare every consumer with committed off/building/unavailable/partially-ready fixtures; unavailable dead-code never becomes zero findings. One engine-backed observation shows plan, doctor and consumers agree from building to ready. Unsupported semantic agrees on cause without retries. Default-on unobserved indexes report unavailable, available false, `reason:"default"`, `unavailable_reason:"runtime_not_observed"`. Explicitly enabled unobserved indexes use reason configured. Configured-off unsupported or unobserved indexes report off, available true, reason configured, unavailable_reason null. Observed ready/building indexes retain their derivation reason and null unavailable_reason. Test default/configured provenance for tools and capabilities, accepted tier overrides, and ignored trust-protected attempts. Registered blocked tools remain ready with available false and a separate cause; disabled tools are off/available true. Consumer off/building analysis codes remain distinct from failure causes. Resolution/notices precede downloads/builds; missing file settings default on without rewriting.
- **Retired-key translation and auto-migration.** Retain every baseline parity fixture; regenerate Rust/TS snapshots with matching nested indexes and no removed resolved fields. Cover every retired key, seven tool aliases, precedence conflicts, runtime gates, surface/hoist combinations and tier/harness placement. `["aft_glob"]` translates to `["glob"]` without an unknown-name warning on all four adapters at every version. Pin literal resolved lists for user-base `tool_surface:all|recommended|minimal` and `hoist_builtin_tools:false`, each also with explicit empty disables. `tool_surface:all` alone yields `[]`; recommended/minimal contain move/delete. Disables generated from the user file's base block union with move/delete defaults; `disabled_tools:[]` overrides generated disables in the same block. Runtime-only gates never generate disables. Rust user auto-migration and explicit fix preserve equivalent intent, including generated empty lists. Verify one user rewrite/backup/notice, no second rewrite, byte-identical project files after OpenCode and Pi loads, and translation on read-only or fenced user files. Invalid current values still follow ordinary rejection/last-good reload rules.
- **Already-retired GitHub aliases.** Ordinary loading, user auto-migration and explicit doctor fix translate `gh_read.enabled` and `gh_shim.enabled` with the same canonical/master/alias precedence. Test conflicts and fix/reload equivalence with binary overrides. Canonical Zod/Rust schemas contain no alias enable carriers; translation happens before validation and capability reads use github fields. `gh_shim.binary_path` alone still loads and appears in canonical schemas/artifacts. These aliases remain separate from the shared policy path table.
- **GitHub preservation.** Master true without leaves enables neither read nor write. Master false generates three false leaves; explicit leaves win with conflict warnings, including shim true. Write true implies effective read on across every adapter even with explicit read false. The usable write-only read row is configured false, effective ready, available true, reason `implied by github.write`, unavailable_reason null. With a missing runtime prerequisite it becomes unavailable/available false but retains the same derivation reason and puts the cause only in unavailable_reason. Checking write checks and locks read; unchecking releases the lock and restores the independent choice. Interactive/yes write-only save writes write true with read absent; assert exact JSONC key sets. Preserve independently explicit read choices and omitted partial-answer fields without defeating implication. Release notes identify shim precedence, not a removal of write-implies-read.
- **Notice identity and delivery.** Plugin notices use configured delivery with log fallback; CLI uses stderr and plan stdout stays JSON. Two concurrent processes loading unchanged inputs deliver/persist one ordinary notice. Shared Rust/TS projection fixtures prove comments, formatting, key order and unrelated edits do not change digest; projected legacy/canonical/default-transition presence or values do. Equivalent inputs using different legacy names intentionally differ; disabled-list order/duplicates do not. Changed identity redelivers only while a warning applies. Test read-only config and unwritable state. False retained runtime gates warn when no disabled list is supplied and restrict runtime only; top-level enabled:false instead translates to tool disables with an index-building notice. Unknown disabled names produce one sorted aggregate warning per operation, including setup load/write without duplication. Hashline warnings follow their per-load rule. Retired alias notices cannot become rejection errors.
- **Fix scope and failure.** Doctor fix preserves comments/unrelated keys and trust protections. With only a retired-key project file, invocation inside the project explicitly repairs it; an unaffected user file stays byte-identical. Without a project file no project file is touched. Cover all embedded harness blocks and leave unrelated legacy files untouched. Multi-file partial failure exits nonzero, keeps successful repairs and leaves failed files unchanged. Setup/reconfigure accept retired keys through translation; ordinary loading does not write the project file.
- **Trust and host survival.** Project direct/translated disables of every protected name are ignored and logged. Project master false affects only unprotected tools; project hoist false cannot disable host slots. Other project disables union without re-enabling user disables. User host-slot disables preserve native tools on every harness. Project indexes cannot re-enable user-disabled indexes. Existing sandbox/privileged protections remain green.
- **Setup context and persistence.** Snapshot v1 plan against committed catalog tuples, grouped layout with separate grep/glob, semantic cost text and written JSONC. Same base under two distinct frozen harness IDs and inside/outside a project yields specified effective differences without changing base configured/source values. Cover every accepted selector; every value outside the frozen list fails without writes/plan output. Explicit selector wins over inherited context; absent both applies no harness override. Do not equate four registration surfaces with four selector IDs. Cover mixed/group selection, companions, overrides, reruns, yes on missing/existing files and partial answers. Unsupported default semantic reports default/configured true, proposed false, reason default and the cause only in unavailable_reason; interactive/yes persists false, partial omission preserves omission, explicit true stays true. Unknown plan versions/IDs, bad types and incompatible flags fail without writes. With base `["aft_move","aft_future_tool","typo_name"]`, no-toggle interactive, partial answers and existing-file yes preserve unknown entries and warn once. Empty desired disables write `[]`. Preserve unrelated comments/keys and existing harness registration boundaries. Governance settings have no selectable rows; the bash sub-features compress/rewrite/background do, under the bash row.
- **Artifacts and release.** Doctor reports all catalog configured/effective/source values with the shared derivation/availability matrix. Canonical schemas/artifacts/docs contain neither removed enable inputs nor duplicate tools; retain shim binary configuration and canonical bash runtime state. Migration references are allowed. Schema generation, drift guards and parity tests pass. Packaging asserts concrete new-policy versions and excludes already-retired aliases. Release notes enumerate removals, defaults, costs, in-memory translation/user auto-migration and intentional migration deltas.

## Non-goals

- Moving setup into `ck setup` (future work; this change only makes the feature list reusable).
- Making the subc daemon the default transport.
- Changing how any feature works internally (ranking, index formats, bash compression, permissions).
- Redesigning the fleet governance keys (`github.shim`, `git.co_author`, sandbox) beyond keeping them out of the wizard.
- New tools, or removing `aft_move`/`aft_delete`.
