# Historical registration and configuration inventory

These are branch-point observations for AFT 0.57.2, not descriptions of the
current service. The JSON inventories retain the original source locations.

`registration-inventory.json` pins 1,536 literal pre-change registration sets: four adapter projections × three surfaces × two hoist choices × six binary gates (`search_index`, `semantic_search`, `backup.enabled`, `inspect.enabled`, effective bash enabled, effective bash background). Its `historical_gate_removals` pins the exact name differences for each adapter/surface/hoist profile. `canonical_tools` is the new-policy tool-name universe; `historical_aliases` contains all seven old prefixed host names, including `aft_glob`. `conditional_variants` records hashline schema selection and Pi/OMP's host-dependent PowerShell slot. OpenCode V2 projects the V1 definitions. Pi and OMP run the same registration function, with distinct host detection. URL/web, GitHub and LSP are capabilities of existing names, not additional tools.

## Historical bash registration gates (literal names)

For `bash:false` or effective `resolveBashConfig(...).enabled:false`, with the other gates on and background true, the old gate removes the following names **relative to bash enabled in the same surface/hoist profile**:

| Adapter | Surface | Hoist true removes | Hoist false removes |
| --- | --- | --- | --- |
| OpenCode V1 | minimal | `[]` | `[]` |
| OpenCode V1 | recommended/all | `["bash","bash_kill","bash_status","bash_watch","bash_write"]` | `["aft_bash","bash_kill","bash_status","bash_watch","bash_write"]` |
| OpenCode V2 | minimal | `[]` | `[]` |
| OpenCode V2 | recommended/all | `["bash","bash_kill","bash_status","bash_watch","bash_write"]` | `["aft_bash","bash_kill","bash_status","bash_watch","bash_write"]` |
| Pi | minimal/recommended/all | `["bash","bash_kill","bash_status","bash_watch","bash_write"]` | `["aft_bash","bash_kill","bash_status","bash_watch","bash_write"]` |
| OMP | minimal/recommended/all | `["bash","bash_kill","bash_status","bash_watch","bash_write"]` | `["aft_bash","bash_kill","bash_status","bash_watch","bash_write"]` |

The Pi/OMP PowerShell variant removed `powershell` (hoist true) or
`aft_powershell` (hoist false) when bash was disabled. The variant only applied
when the host enabled PowerShell or `bash.powershell_tool` was true.
`background:false` removed the four bash companions on a surface that
registered bash, or whenever Pi/OMP registered PowerShell.

A missing top-level `bash` defaulted off on minimal and on with background on
for recommended and all. Explicit `bash:true` or an object enabled it even on
Pi/OMP minimal. OpenCode minimal never used hoisting. `backup.enabled:false`
removed `aft_safety` on all surfaces. `inspect.enabled:false` removed
`aft_inspect` on recommended and all, and nothing on minimal.

## Raw-to-resolved carriers (literal paths)

| Raw input carrier | Resolved/configure carrier | Registration interpretation |
| --- | --- | --- |
| `user aft.jsonc` → `RawAftConfig.disabled_tools: Option<Vec<String>>` / TS `AftConfig.disabled_tools?: string[]` | `Config.disabled_tools: Vec<String>` / TS resolved `disabled_tools: string[]` → configure `config:[{tier:"user",source,doc}]` plus flat resolved fields | Preserve absent versus explicit `[]` through translation; inject `["aft_move","aft_delete"]` only when user base lacks a complete explicit/migrated choice. Resolved `[]` is serialized. |
| `project aft.jsonc` → `RawAftConfig.disabled_tools` / TS `AftConfig.disabled_tools` | merged resolved `Config.disabled_tools` | Project additions union after user/harness; protected host slots and `aft_safety` are ignored and logged. |
| `harnesses.opencode`, `harnesses.pi` (embedded raw tiers) | active Rust `Harness::Opencode` / `Harness::Pi`, then `apply_harness_override` before trust merge | OpenCode V1/V2 select `opencode`; Pi/OMP select `pi`. No raw `harnesses.omp` selection exists in current Rust parser. |
| `search_index`, `experimental_search_index` | `indexes.trigram` | Legacy precedence: canonical leaf, immediate legacy, experimental alias. |
| `semantic_search`, `experimental_semantic_search` | `indexes.semantic` | Backend is runtime readiness, not a registration gate or config readiness carrier. |
| `callgraph_store` | `indexes.callgraph` | Callgraph registration independent of index status. |
| `tool_surface`, `hoist_builtin_tools`, top-level `enabled`, false `backup.enabled`, false `inspect.enabled`, false `bash` | generated `disabled_tools` names before merging | Preserve literal old gate sets from `registration-inventory.json`; explicit canonical list wins within the raw block. Runtime settings remain distinct. |
| `github.enabled`, `gh_read.enabled`, `gh_shim.enabled` | `github.read`, `github.write`, `github.shim` | The `gh_*` aliases were already retired and are not part of the new release-policy artifact; preserve `gh_shim.binary_path`. |

The Rust tier carrier was `ConfigTier {tier,source,doc}`. The resolver merged
user and project tiers after translating aliases and applying harness overrides.
The loader kept process state separate from raw settings. Loader boundaries and
settings source locations are in `loader-inventory.json`. Its
`accepted_setup_harness_ids` labels describe four old integrations, not accepted
selector strings. The pinned selectors are in `harnesses.json`.
