# Configuration

AFT uses a two-level config system: user-level defaults plus project-level overrides.
Both files are JSONC (comments allowed). These are the default locations:

| Scope | Path |
|---|---|
| User | `~/.config/cortexkit/aft.jsonc`; on Windows `%APPDATA%\cortexkit\aft.jsonc` |
| Project | `<project>/.cortexkit/aft.jsonc` |

Where this page names `~/.config/cortexkit`, Windows uses `%APPDATA%\cortexkit`. On every
system, a set `XDG_CONFIG_HOME` moves the folder to `$XDG_CONFIG_HOME/cortexkit`.

AFT under the CortexKit service uses `aft.module.jsonc` from the same folder if
that file exists when AFT starts. It replaces `aft.jsonc` for the whole run;
the two files are never merged. Standalone AFT and the OpenCode and Pi plugins
continue to use `aft.jsonc` and never read `aft.module.jsonc`.

By default, a Fonso can read files in the CortexKit settings folder and asks before changing them.
With `file_access.outside_project: allow`, it can also change them without asking. That includes any key or token files still there:
secrets belong in the vault, never in the settings folder. When Subconscious's settings
protection is on, an edit of a module's file that waits for approval becomes a proposal
for you, and an agent's file tools edit that file without asking for access first.
They still ask for `aft.jsonc` and `magic-context.jsonc`, which the OpenCode and Pi plugins
also read without Subconscious, for their module-only counterparts, and for files whose changes
take effect as soon as they are saved. CortexKit's state
folder (`~/.local/state/cortexkit` or its `XDG_STATE_HOME` equivalent), AFT's storage
directory, and the daemon connection file remain blocked. In CortexKit's data folder
(`~/.local/share/cortexkit` or its `XDG_DATA_HOME` equivalent), file tools never open
databases, files with credential names, or the `run` and `signing` folders, and never write
message-bus data. Other files there follow the normal rules for paths outside the project.
`sandbox.close_cortexkit_data` closes the rest of the data folder (see
[Native command sandbox](#native-command-sandbox)).

When Subconscious advertises `config.gate`, AFT declares its settings schema
so the desktop app can display and edit them. AFT uses the user settings that
Subconscious returns, not a separate read of the selected file. With settings protection off,
Subconscious reads that file and supplies the effective values at generation 0.
It notifies AFT when those values change, even though the generation stays at 0.
Settings that require a restart still need one.

On a stamped install, AFT uses the last approved view while a new declaration
awaits approval. If there is no approved view, AFT does not become ready and
does not fall back to the file. If an older service refuses the module file's
name, AFT can read that same file itself when settings protection is off. Standalone
AFT and older daemons that do not advertise `config.gate` keep the existing
file-based settings behavior.

`dev.text_overrides` is a hidden, user-only setting for benchmarks. **Do not use
it outside a dedicated benchmark stack.** Map override names to absolute JSON file paths, for
example `{"dev":{"text_overrides":{"short-bash":"/srv/bench/short-bash.json"}}}`.
Select one for a `tool.catalog` request with `params.text_override`, and check
the reply's `text_override` for the name and SHA-256 digest of the loaded file.
The file must have `"v": 1`; its optional `tools`, `system_text`, and `guides`
objects override the catalog. `system_text` accepts `code`, `commands`, and
`scope`, and replaces only sections that would otherwise render. Tool parameter
paths use dots for properties and `[]` for array items (e.g. `edits[].oldString`).
In `tools.<tool>.parameters`, a string replaces the description and `null` hides
an optional parameter from the catalog; hiding a required parameter is refused.
Replacement text is not shortened or renamed to match the offered tools. AFT
logs a warning if it finds an explicit reference to a tool that is not offered.
Confined sessions still filter web advice from capability guides and system
text, including replacements.
The reply's `schema_digest` still hashes the original admission schema, not the
narrowed catalog schema. Call pins stay unchanged and hidden arguments still work.
Files reload when changed; `aft.status` shows loaded and invalid overrides.
Hiding `read` does not change the edit schema. Turn off hashline when benchmarking
an override that hides `read`, since the model can no longer get the line tags that edits need.

For the removal order and harness-specific registration steps, see [Uninstall](../README.md#uninstall).

OMP uses this same CortexKit user file; register its Pi-compatible plugin with `npx @cortexkit/aft@latest setup --harness omp`.

`bash.watch_sync_max_ms` bounds synchronous `bash_watch` calls in a main session, which should only cover a short remaining wait on a task; it defaults to 120 seconds because longer synchronous waits keep the agent turn occupied. For longer commands, use `bash({background:true})` and let the completion reminder wake you, or use `bash({wait:true})` when the result is needed before anything else. A delegated (subagent) session is not bounded by it; it uses `bash.worker_wait_max_ms` instead. Values are clamped to 1000..=1800000 with a warning; set it to `1800000` in user or project config to restore the old 30-minute cap.

`bash.worker_wait_max_ms` bounds blocking `bash` calls in every session, including heads (`wait: true`, or foreground calls forced to block, such as when `bash.subagent_background` is false). It also bounds delegated (subagent) `bash_watch` calls, including an explicit timeout. Head watches still use `bash.watch_sync_max_ms`. At the limit the command is not killed: it keeps running in the background, and the caller gets its task id, elapsed time and latest output, so it can inspect it, wait again where `bash_watch` is available, or `bash_kill` it. Blocking calls and worker watches push the command's default 30-minute hard kill to at least this long after the wait; an explicit command `timeout` is never extended. The default is `1800000` (30 minutes); a value below `60000` is a config error that drops the `bash` block, not a silent clamp. User and project config may both set it, and harness blocks override it like the other `bash` keys. The key was originally worker-only; its name is retained so existing user and project configurations keep working when blocking head calls use it too.

`bash.changed_files` lists the project files that changed while a shell command ran. Only user configuration can turn it on; a project can only set `"off"`.

- `"off"` (default): nothing is recorded.
- `"list"`: each changed path, marked added, modified or deleted.
- `"diff"`: the list plus a short diff for clean tracked text files, against the version git had when the command started.

The list covers a time window, so changes made by other processes in that window can appear. It comes from the file watcher, so paths the watcher excludes (`.git`, `target`, `node_modules`, ignore rules) are not listed. Before reporting, AFT confirms the watcher has caught up by creating and removing an empty marker file (in `.git/`, or the project root when `.git` is not a folder), waiting at most 300 ms; if it can't confirm, the result says the list may be incomplete. Background commands report in their completion notice, and `runon` commands report only changes seen in the local project. Limits: 40 files and 64 KiB per report, 200 lines and 32 KiB per file diff. Files over 256 KiB, binary files and files that already had uncommitted changes are listed without a diff.

`bash.env` adds fixed variables to every local shell command (for example, `"env": { "TZ": "UTC" }`). Both tiers accept it, with one shape:

- **User tier** always applies. **Project tier** applies when Settings protection is on and the service delivers the project's approved settings. When protection is off or its state is unknown, only projects already on AFT's trust list can set these variables. A linked worktree inherits its main checkout's prior trust unless it was withdrawn from the worktree.
- On the same name, **the user value wins** and the project value is ignored; a project can add names but cannot undo a user's. A harness block's `bash.env` merges its names into that tier's base map instead of replacing it.
- Refused names reject the whole config, naming the key: names that hijack startup, redirect a lookup root, inject into an interpreter or Git, or drive AFT, the sandbox, or a build worker are refused at both tiers, and credentials, identity, proxy, and TLS-trust names are refused at the project tier only. Matching is case-insensitive on every platform.
- `bash.runon_env` (user tier only) lists the `bash.env` names whose value also goes to a `runon` build-server job. Every other value applies to local commands only, a project's values are never sent, and the job's disclosure names what it did not receive.

Per-call `env` entries and the command's own `export` both override configured values, and config and protection changes apply to future commands without a restart. Bash lists the applied names with their tier, never their values, once per session. It also says when protection is off and the project map isn't used, or when a user value shadows a project value. When a command starts while the same trimmed command is already running in the same project and canonical working directory, AFT adds a warning with its task ID, age, and whether it belongs to this session; the command still runs.

`bash.filters` defines named filters for compressed shell output. Use the same sections as in a TOML filter, written as JSON. For example:

```json
{
  "bash": {
    "filters": {
      "example-tool": {
        "strip": { "patterns": ["^Progress:"] },
        "cap": { "max_lines": 30, "keep": "tail" }
      }
    }
  }
}
```

If `filter.matches` is omitted, the name is the command to match. A settings file can define up to 50 filters, each up to 4 KiB as JSON. AFT names and skips definitions that exceed those limits or fail to compile. Project filters take precedence over user filters, which take precedence over built-ins when they match the same command. Within each tier, a valid setting replaces a filter file of the same name.

User filter settings always count. With the default `bash.project_filters: "trusted_only"`, project filter settings follow the same trust rule as `bash.env`. The project's legacy `.cortexkit/aft/filters/` folder still needs prior trust of that checkout; approving the settings file doesn't approve that folder. Nothing in that folder is converted. Set `bash.project_filters: "always"` in your own settings to use both project filter settings and legacy filter files without approval or prior trust. This does not allow project `bash.env`.

On Linux, daemon mode puts bash tasks, sandboxed or not, in systemd user scopes by default (`bash.linux_scope: true`). Tasks can continue to run through an AFT module restart while the same systemd user manager is active.

Use user config to set `bash.linux_scope: false` and disable these scopes. Projects cannot change this option or its ceiling. Changes apply to future tasks only. Standalone mode and sandboxed PTY tasks do not use these scopes. A PTY task ends with AFT, with or without a scope. If `systemd-run`, the user manager, or the unified cgroup view is unavailable, AFT uses its usual process-group launch path.

`bash.linux_scope_max_runtime_secs` is a user-only integer from `1` through `4294967295`. Its default is `86400` (24 hours). With no explicit `timeout`, a new worker wait does not extend the scope ceiling. With an explicit `timeout`, the scope limit is that timeout plus 60 seconds, or the smaller of this setting and 24 hours if that is longer, so that a running task's timeout can still be extended. AFT itself ends the command at its timeout; the scope limit matters only if AFT stops and doesn't come back. AFT's per-call timeout and default background-task deadline still apply.

A same-user command can move processes with `systemd-run --user` to a different cgroup, where the memory limit, scope kill, and time limit do not apply.

After replay, AFT uses the wrapper's `io/exit` marker for the command's exit code. If the exit marker is missing and the recorded process has exited, AFT reports an unknown outcome (`FateUnknown`). An unreachable user manager does not change a live task's `Running` status. Systemd unit results do not prove a shell exit code. Logout, a host restart, or a user-manager stop can end the tasks.

To stop all task scopes for your user, run `systemctl --user stop aft.slice`. WARNING: This command stops tasks from all AFT instances for that user.

The daemon maintainer must supply the `module.draining` handler independently. Task scopes do not install that handler.

`bash.memory_limit_mib` optionally caps aggregate memory for each local command, including foreground, background, and PTY commands. It is off by default; set a positive integer in MiB (for example, `4096` for 4 GiB; maximum `4294967295`) in user config. Projects may tighten the cap, never raise or remove it. Changes affect future commands; there is no per-call override. Remote `runon` jobs use the build server's own limits and are not covered.

`bash.priority` (user tier only) defaults to `"normal"`. Choose Give way to your apps (`"low"`) if builds, tests and other commands of your Fonsos, or the indexing of a new project, slow your own apps down. Those then stay quick, but large builds and the first index take longer, on a Mac several times as long. Searches and index work that a call is waiting for run at normal priority. Changes take effect for new work without restarting AFT.

On Linux, local agent shells always raise their `oom_score_adj` to `1000` before running the command, so the kernel prefers them and their descendants over AFT and desktop processes during an out-of-memory event; this has no setting and does not change AFT's own value. If the adjustment cannot be verified, the command still runs, AFT logs one warning per process, and the `bash_oom_priority_failures` health counter records the failures.

- **Linux:** cgroup v2 `memory.max` in the task's own scope when daemon scopes apply. This limit includes descendants in different process groups. The `memory.swap.max` and `memory.oom.group` controls apply to that cgroup. AFT refuses a scoped launch if it cannot set the necessary memory controls. Other local tasks use a delegated cgroup when available. If the delegated cgroup is unavailable, the result names the process-group RSS watcher fallback.
- **Windows:** a job-object aggregate memory limit refuses allocations; AFT stops the job when a limit notification or peak accounting confirms the cap was hit.
- **macOS:** a physical-footprint process-group watcher samples every 500 ms. Fast allocations can overshoot for a fraction of a second, and processes that leave the group are not counted. The Linux watcher has the same limits. Watcher scans are bounded to 4096 processes and stop the command explicitly if accounting cannot complete.

On macOS, `bash.disclaim_privacy: true` makes agent shells (including background, PTY, and governed `gh` commands) responsible for their own privacy permissions instead of inheriting the supervisor's grants. It defaults to `false`; user config controls it and project config may only turn it on. It is live-reloadable for future commands, not already-running children, and accepted but inert on other platforms. Disclaimed shells cannot rely on inherited access to protected folders such as `~/Downloads`; agents should use AFT's in-process `read` tool for those files (`grep` and `glob` are also unaffected). If macOS cannot apply the responsibility attribute, AFT refuses the command with `privacy disclaim unavailable` rather than running it with inherited grants. Effective per-root settings appear in health, and the first disclaimed command logs an informational message per session.

Background-task completion and pattern-watch notices are delivered only to the session that started the task; other sessions bound to the same project may still inspect or stop the task by ID.

Older installs used per-harness paths (`~/.config/opencode/aft.jsonc`, `~/.pi/agent/aft.jsonc`,
and their project-level equivalents). On first load, the plugin migrates them to the CortexKit
location automatically and leaves a `.MOVED_READPLEASE` marker behind.

## Harness-specific overrides

Use the top-level `harnesses` object when the same machine runs more than one AFT host. Each
entry may set any normal config field except `harnesses` when AFT or a plugin reads the file
itself. When Subconscious supplies the settings, an entry may set only settings that apply per
session or call: for example, `lsp` accepts only `diagnostics_on_edit`, and `sandbox` only
`read_deny`, `write_allow` and `write_deny`. Nested `harnesses` objects are ignored with a warning. Unknown harness names are ignored so a shared config remains forward-compatible.

For the active harness, AFT resolves settings in this exact order:

1. base user config
2. user `harnesses.<active>` override
3. base project config
4. project `harnesses.<active>` override

An override wins within its own tier. The existing project trust boundary is applied only after
its harness override is combined: project harness overrides can change project-safe fields such
as `edit_mode`, but cannot supply user-only settings such as LSP executable configuration,
semantic credentials, subc transport, or sandbox weakening.

For example, keep every tool on OpenCode while Pi keeps its native `grep`
(a harness block can only add disables to the base list; removing a base
disable requires editing the base list):

```jsonc
{
  "disabled_tools": [],
  "harnesses": {
    "pi": {
      "disabled_tools": ["grep"]
    }
  }
}
```

## Storage Root Environment Override

AFT does not reserve a minimum amount of free disk space for index writes. You manage the available space on the storage or cache volume. If a cold build, meaning fill, or fold runs out of space or exceeds a filesystem quota, AFT pauses those large writes for that repository and its worktrees. Edit publications can still run. If an edit publication fails for lack of space, AFT pauses both kinds of writes. The last complete index stays available, but it may not include the newest changes.

AFT can retry a paused write once free space grows by at least 1% of the volume's capacity, up to 1 GiB. It measures that growth from the smaller of the free space before the failed attempt and after cleanup. Without that much growth, a paused write becomes eligible to retry after 30 minutes. If free space cannot be measured, it retries with increasing delays from five seconds up to 30 minutes. A successful write clears the pause for its kind of work.

On Unix, AFT storage is owner-only (0700 directories and executables, 0600 files), and existing loose storage directories are tightened when opened without walking their contents.

For a missing checkout folder, index retention uses a one-day age window from the last bind when the persisted binding verifies a linked Git worktree, and seven days for main checkouts or older/unknown bindings; reader, pin, lease and mount protections still apply.

Set `AFT_STORAGE_DIR` to place AFT's SQLite databases, WALs, writer leases, and indexes on a local disk when `$HOME` is NFS-mounted (for example on corporate or HPC systems). The variable is process state, not a JSONC configuration key, and an empty value is treated as unset. Relative values are resolved to an absolute path at first read; `~` and `~/...` are expanded using the current user's home directory.

Storage resolution is identical for plugins, standalone binaries, and warmup:
`AFT_STORAGE_DIR` (explicit override) > `XDG_DATA_HOME/cortexkit/aft` when set > the platform data directory (`~/.local/share/cortexkit/aft` on POSIX, or `%LOCALAPPDATA%/cortexkit/aft` on Windows with its documented fallbacks). The statfs-based root key refuses to combine storage roots from different filesystems, preventing a local override from silently sharing indexes with the old NFS root.

On macOS, AFT flushes its own files and directories with plain `fsync()` by default for faster edits and shell commands. Set `durability.macos_full_sync: true` at the top level of the user config (`~/.config/cortexkit/aft.jsonc`) to restore full drive-cache flushes (`F_FULLFSYNC`, falling back to `fsync` on unsupported mounts); project values and values in `harnesses.<name>` blocks (even in user config) are ignored because the policy is process-wide, and changes apply to the next sync without a restart. Plain `fsync` gets data to the drive but not out of its volatile cache, so a power loss can lose the last few writes; a daemon kill or OS crash loses nothing extra. The setting has no effect on Linux or Windows, or on SQLite, which keeps plain `fsync` with `PRAGMA fullfsync` off.

AFT caches the login-shell PATH probe in `<storage_dir>/effective-path.json`. The cache records the shell startup files and is invalidated when one is created, removed, or changes size or modification time. A cached timeout stores a null PATH, so a blocked shell profile delays only the first launch after its startup files change; AFT refreshes the cache in a detached helper for a later launch.

While AFT runs, it reads the search path again after a change to a start file, so a program that you install later is found without a restart. Before a command starts, but at most once in 10 seconds, AFT compares the time and size of the start files with what they were at the last read: `/etc/paths`, `/etc/paths.d`, `/etc/profile`, `/etc/environment`, and the usual files of zsh, bash or fish in the home folder, `ZDOTDIR` and `XDG_CONFIG_HOME`. On Windows, it compares the user's and the computer's `Path` in the registry. The comparison and the new read run in the background; a command never waits for them and still uses the old path. If the read fails or takes too long, the old path stays. The log gets one line for each change, without the path itself. Running language servers and commands keep the path that they were started with.

### Rebuildable cache root (`storage.cache_dir`)

Set this **at the top level of the user config only** to keep large, rebuildable artifacts on a separate local volume, for example a no-backup APFS volume:

```jsonc
{
  "storage": { "cache_dir": { "kind": "dir", "path": "/Volumes/AFT-Caches" } }
}
```

The path must already exist and be absolute after home-directory expansion (`~` alone or a path beginning with `~/` or `~\`). AFT never creates this directory. It creates only its owner-only `aft/` namespace inside it (0700 directories and 0600 files on Unix). Existing namespaces must have an ownership marker whose random registration ID and directory identity match this storage root's durable registration; copying a marker into an unrelated directory cannot enroll it. Cache locations cannot overlap the durable storage root or an artifact namespace belonging to any configured storage root. Project values and **all harness overrides, including user harness overrides**, are dropped with a dropped-key notice: one storage root has one cache location, so borrowers on different harnesses see the same owner artifacts. A change takes effect on configure/reconnect, not a live config reload.

A path that runs through symlinks (macOS `/var` or `/tmp`, a symlinked home, an alias of a `/Volumes` mount) is resolved once when the directory is first used and pinned by device and inode; if the configured spelling later names a different directory, caches turn off as below. The same applies to a storage root reached through a symlink. Inside AFT's own folders symlinks are never followed. A missing directory, non-directory, failed write probe, changed remembered directory identity, or unusable namespace emits `cache_dir_unavailable`: `storage.cache_dir <path> is unavailable (<reason>); AFT is running without its caches until it is back.` There is **no fallback to the storage root**. Trigram, semantic, callgraph, views/blobs, symbol-disk and inspect lanes do not open or build disk caches. Search still returns its bounded fallback walk with an honest partial trailer; semantic/callgraph and health report the typed unavailable reason. Every configure re-checks the directory. The background index coordinator probes immediately on its first check and then at most once a minute for each storage/cache-directory identity pair. It verifies each context's ownership before resuming caches through configure; the warning/reason clears when usable. An unreadable user config, one that does not parse, or one whose `storage` section or any `harnesses.<name>.storage` override is invalid emits `cache_dir_config_unknown` (the reason names the failing section) and keeps caches off rather than assuming the setting was unset; repair the user config and reconnect to revalidate its cache location. An invalid value in any other section is reported by normal config validation and leaves caches on.

After first successful use, AFT remembers the configured directory's device/inode identity (Windows volume serial/file id) and volume UUID when available in durable `retention/cache-parents.json`, not on the cache volume. A mismatch reports `cache_dir is not the volume it was` and keeps caches off; selecting a new path starts fresh. On macOS, `/Volumes` itself is refused, and a path below `/Volumes/<name>` on the system or Data volume is treated as an unmounted-volume stub, even on first use. First enrollment requires a cache parent on a different device from the durable storage root (or its nearest existing ancestor). A same-device directory, including an unmounted mount-point stub outside `/Volumes`, is refused with `cache_dir_on_storage_device`, visible in configure warnings, health/memory census and doctor. A previously registered parent still has to pass the saved-identity check on every bind.

The artifact root, `<storage.cache_dir>/aft`, contains `views/`, `blobs/`, `callgraph/`, `semantic/` (including local embedding and reranker models), `index/`, `symbols/` and `inspect/`. Views and blobs always share this root and volume. Writer leases, reader markers, publication temporaries and retention trash stay beside their cache artifacts, so moving caches does not introduce cross-volume publish or retirement renames. Health, memory census and `aft doctor` report the cache location. `AFT_CACHE_DIR` still controls downloaded binaries and language-server packages; it is not this setting.

Leaving the setting unset or choosing `{"kind": "default"}` preserves the existing layout for a storage root that has never used a cache directory. Once a storage root has kept its caches in a cache directory, choosing `default` or removing the setting keeps caches off with `cache_dir_unavailable`. Choose `{"kind": "main_disk"}` to deliberately return caches to the storage root. AFT rewrites older values on load: a path string becomes `{"kind": "dir", "path": "…"}` and `null` becomes `{"kind": "main_disk"}`. Storage sections and storage-like misspellings (such as `storge` or `cachedir`) are `invalid_cache_config` errors, not defaults. Unknown sections whose values contain `cache_dir` and section names within two single-character edits of `storage` are treated as storage-like; unrelated unknown keys retain the existing warning/partial-load behavior. The distinct process-state name `storage_dir` is not interpreted as a cache-parent selector. Durable state stays in the storage root selected above: `aft.db` and its WAL/SHM, checkpoints, harness backups and bash tasks, shims, retention metadata, artifact-owner manifests, dSYMs, logs, `engram-catalog.json` and `trusted-filter-projects.json`. ENGRAM's catalog remains relative to that storage root and declares only folders that actually exist there; caches on another volume are not catalog entries.

Changing the setting builds fresh caches; nothing is migrated. Stop AFT sessions using the storage root being cleaned. Updated cache-using processes, including standalone sessions and `aft index`, hold a shared kernel lock at `<storage_dir>/retention/daemon-use.lock` before cache access; the main process retains it until the main process exits. Configuration snapshots hold a lease for any additional storage root they select. Cleanup takes the same lock exclusively before preparing cache namespaces and retains it across inventory, confirmation and deletion. For this release's upgrade window, a conservative host-wide subc-daemon check additionally refuses cleanup while a daemon is running, including older daemon versions that do not hold the root lock. Stop those daemons before cleanup. `aft doctor --fix` reclaims only `views/`, `blobs/`, `callgraph/`, `semantic/`, `index/`, `symbols/` and `inspect/` inside recorded, marked, inactive artifact roots. It never removes unmarked folders under the durable storage root.

For the original storage-root caches, run the separate `aft cache clean-old` operation (also available via `npx @cortexkit/aft cache clean-old`). This is an explicit, confirmation-gated exception for old unmarked caches: **only** `views/`, `blobs/`, `callgraph/`, `semantic/`, `index/`, `symbols/` and `inspect/` directly under the resolved durable storage root are eligible. The root must already contain a regular `aft.db` or its matching AFT owner marker; cleanup cannot create its own ownership proof. It must not be the active artifact root, and `storage.cache_dir` must be active, enrolled and on a different device. Harness folders, other names and durable state are never selected. Symlinked or foreign-device domains, nested mounts and hardlinked files refuse the operation. The prompt lists every exact candidate path and byte size plus the total, then requires the exact word `delete`; without a terminal, explicit `--yes` is required. See `aft cache clean-old --help` for this exception and its prerequisites.

Both operations preflight every root and candidate before deleting anything, refuse live daemons independently of cache leases, and delete through pinned directory handles. Cache directory/file creation also walks from the admitted root handle, refusing symlinks and foreign mounts below it; a pathname is not reused as creation authority after that walk. Root/candidate symlinks, changed identities, nested mounts and aliases of durable or active directories refuse cleanup. Preflight is read-only and refuses symlinks, special files and linked coordination files anywhere it inspects; marker inspection and any marker sweeping use bounded, no-follow, directory-handle-relative operations. Existing coordination files also refuse cleanup rather than being reclaimed or heartbeated: stop their owner and repair stale locks before retrying. Each context holds `.aft-in-use.lock` shared while using a root, including retired roots with in-flight readers; cache/semantic/symbol/writer locks and pins provide additional protection. Unavailable configured roots refuse cleanup altogether. Partial failures report completed removals and partial-directory progress. On Windows filesystems without POSIX delete disposition, an accepted legacy disposition counts as removed with a `removed_with_warning` entry explaining that removal remains pending until handles close. Root directories and durable state are never removed; ordinary startup and plain `aft doctor` do not delete caches.

Background retirement records the validated source and top-level member identities in `.aft-retirement.json` before moving data into domain- or mount-local trash. The reaper checks that proof on every retry and keeps it until the payload has been removed, so interrupted unlinks can resume without trusting a replacement directory. Unverified or pre-existing trash without a matching proof is retained rather than guessed to be safe. Mount-local pending hints remain on durable storage and are cleared only after the matching trash generation and its directory barriers have completed.

Protection censuses, size inventories and recursive removal each have a 64-level depth limit, a one-million-entry budget and a 60-second traversal deadline. An incomplete census or inventory refuses deletion, including when durable state contains a nested mount whose identities cannot safely be enumerated. A removal that exceeds its budget after preflight stops and reports any partial progress; inspect the oversized tree before retrying.

## Uninstall paths

Delete the user and project config files listed above, then delete the data roots below. A non-empty environment override takes precedence over the corresponding default.

**Shared storage root** (`AFT_STORAGE_DIR`): if unset, AFT uses `XDG_DATA_HOME/cortexkit/aft/` when `XDG_DATA_HOME` is set. Otherwise, POSIX uses `~/.local/share/cortexkit/aft/`; Windows uses `%LOCALAPPDATA%/cortexkit/aft/`, then `%APPDATA%/cortexkit/aft/`, then `%USERPROFILE%/AppData/Local/cortexkit/aft/`. This root contains indexes, databases, background-task records, logs, and backup history.

**Rebuildable artifact namespaces** (`storage.cache_dir`): if configured, also remove the registered `<storage.cache_dir>/aft/` namespace and any inactive namespaces recorded in the storage root. Do not delete the cache parent itself: it may contain unrelated data.

**Downloaded-binary and LSP cache** (`AFT_CACHE_DIR`): if unset, POSIX uses `${XDG_CACHE_HOME}/aft/` when `XDG_CACHE_HOME` is set, otherwise `~/.cache/aft/`. Windows uses `%LOCALAPPDATA%/aft/`, then `%APPDATA%/aft/`, then `%USERPROFILE%/AppData/Local/aft/`. The `bin/`, `lsp-packages/`, and `lsp-binaries/` subdirectories are under this root.

The backup store treats its on-disk tree as authoritative across processes; deleting the storage root permanently deletes undo history for past edits, but does not delete project files.

## CPU profile

On macOS, profile a running AFT subc daemon with its matching release dSYM in one command:

```sh
npx @cortexkit/aft doctor --profile 4
```

`--profile` accepts an optional sampling duration in seconds. The command finds a single
`aft --subc` or `ck-aft --subc` process (or use native `aft profile --pid <pid>`), verifies the
running image UUID against a local or downloaded dSYM, and reports a running-versus-waiting
thread census. Pass `--json` through to the native command for tooling.

```text
AFT CPU profile (macos-sample)
pid: 48123
Thread census (running / total):
  48124 search-worker: 392 / 400 running (8 waiting) — search_index
Top inclusive running symbols:
    392 aft::search_index::build ...
```

Raw sampler output is withheld unless native `aft profile --raw` is explicitly requested.

### Release symbols

GitHub release assets include separate symbol archives for both `x64` and `arm64`:
`aft-darwin-<arch>-dsym.zip` on macOS, `aft-linux-<arch>-debug.zip` on Linux, and
`aft-windows-<arch>-pdb.zip` on Windows. Always use the archive from the **same
release and architecture** as the executable that produced the stack or dump.
These archives are not installed by npm and are not runtime dependencies. The
executables retain only the small debuglink (Linux) or PDB reference (Windows),
not the debug payload. The release build checks ELF build IDs and Windows PDB
GUID/age pairs before uploading the archives.

On Linux, unpack the archive and compare the `Build ID` printed for the shipped
executable and `aft.debug`, then resolve an address with GNU binutils:

```sh
unzip aft-linux-x64-debug.zip -d symbols/linux-x64
readelf -n ./aft-linux-x64
readelf -n symbols/linux-x64/aft.debug
addr2line -e symbols/linux-x64/aft.debug -f -C 0xADDRESS
```

Use an ELF-relative address, not an ASLR-relocated process address: subtract the
image's load bias using the crash/core mappings first. For ARM64, use the ARM64
archive and an architecture-capable tool such as `aarch64-linux-gnu-addr2line`.
The shipped executable's optional `.gnu_debuglink` names `aft.debug`; the program
still runs when the debug file is absent. A detached debug ELF may make some
`readelf` versions warn about its absent program interpreter; its build ID remains
readable and must match.

On Windows, unpack `aft-windows-x64-pdb.zip` (or the ARM64 archive) into a symbol
directory, retaining the PDB's archived filename. Cargo may name the original PDB
with a hash; the archive preserves the name referenced by the executable. Open
the crash dump in WinDbg with the matching release executable available, then:

```text
.sympath+ C:\symbols\aft
.reload /f
lmv m aft*
kv
```

WinDbg checks the PDB GUID and age against the executable's CodeView reference;
do not force-load a mismatched PDB. `lmv` shows symbol-loading status and `kv`
prints the symbolized stack. In Visual Studio, the Modules window's **Load
Symbols** command can point at the same extracted directory. Release symbols
contain function names and line tables, not full local-variable/type information.

## Config Options

### Memory profile (user config only)

Set `"memory": "lean"` or `"balanced"` at the top level of your user
configuration. Project values and values inside `harnesses.*` are ignored with
the user-only-key notice, even when malformed.

| Value | Trade-off |
|---|---|
| `lean` | Uses less memory and can build more slowly: a smaller shared block cache, four call-graph resolver threads on Linux and macOS, and immediate return of freed memory on Linux. Windows keeps all CPUs because limiting resolver threads did not lower the measured peak and made builds slower. |
| `balanced` | Keeps the previous resource limits. |

When omitted, AFT chooses from total physical RAM: below 8 GiB selects `lean`,
otherwise it selects `balanced`. If RAM cannot be read, it uses `balanced`. Health output includes
`memory_profile: { value, source, total_ram_bytes }`; `source` is `config` or `auto`
and unavailable RAM is reported as `null`.

The shared block cache holds 128 MiB in `lean` and 256 MiB in `balanced`.
Both modes keep the same limits for simultaneous builds of uncached indexes,
call graphs held in memory, jobs that prepare meaning-search data, and build
caches.

Changes apply to subsequent builds, cache sizing, and admissions without a
restart. Work already admitted keeps its profile. Meaning search is not disabled
by `lean`; its own settings still control whether it runs. The allocator change
applies only to Linux builds using jemalloc, not macOS or Windows.

The unused `callgraph_chunk_size` key is removed. From 0.67, user configuration
that still sets it is refused with `removed_config_key`; projects drop it with a
notice. Run `npx @cortexkit/aft doctor --fix` to remove it.

- `index`: Configure indexes for folders even when no session is open in them. By default, no folders are configured for standing indexing.
- `index.roots`: List the folders to index, with a path and a list of indexes to build for each folder. The default is an empty list.
- `type_checker_timeout_secs`: Maximum time in seconds for an external type checker to run. The default is 30 seconds.

Omit an optional setting instead of using `null`.

```jsonc
{
   // Edit/read surface: "default" (default) or "hashline". User and project
   // tiers both accept this key; ordinary project-over-user precedence applies.
   "edit_mode": "default",

   // Optional existing rebuildable-cache parent, user base only. Omit to keep
   // the default storage-root layout. See "Rebuildable cache root" above.
   // "storage": { "cache_dir": { "kind": "dir", "path": "/existing/cache-parent" } },

   // Optional machine-local profile; user base only. Omit for automatic choice.
   // "memory": "balanced",

  // Auto-format files after edits. Default: false. When enabled, formatting is
  // queued and runs after ~90s without further edits to the file.
  "format_on_edit": false,

  // Let read, aft_outline and aft_zoom take a `ref` argument that reads a file
  // as it is at a git revision. Default: false. User and project tiers.
  "revision_reads": false,

  // Auto-validate after edits: "syntax" (tree-sitter, fast) or "full" (runs type checker)
  "validate_on_edit": "syntax",

  // Per-language formatter overrides (auto-detected from project config files if omitted;
  // "nix" has no auto-detection and formats only when set explicitly to "nixfmt")
  // Keys: "typescript", "python", "rust", "go", "nix"
  // Values: "biome" | "oxfmt" | "prettier" | "deno" | "ruff" | "black" | "rustfmt" | "goimports" | "gofmt" | "nixfmt" | "none"
  // "nixfmt" is accepted only under the "nix" key: it formats Nix files only, so
  // pairing it with another language drops just that entry when the file is read
  // (the Rust resolver warns; the plugins warn and drop the entry, and the
  // editor schema rejects it) instead of
  // disabling that language's formatter detection — the map's other entries stay
  // in effect and a lower-precedence config file's value for that language survives.
  // Harness blocks follow the same rule: a refused pair is dropped from the
  // block (the notice names harnesses.<name>.formatter) and the block's rest
  // still applies; a block's formatter map as a whole replaces the file's —
  // unless refusal emptied it, which folds as no formatter override, while an
  // explicitly empty {} still replaces and clears, as written.
  "formatter": {
    "typescript": "biome",
    "rust": "rustfmt"
  },

  // Per-language type checker overrides (auto-detected if omitted)
  // Keys: "typescript", "python", "rust", "go"
  // Values: "tsc" | "tsgo" | "biome" | "pyright" | "ruff" | "cargo" | "go" | "staticcheck" | "none"
  "checker": {
    "typescript": "biome"
  },

  // How missing formatter/checker/LSP warnings appear after configure.
  // Default: "toast" — 10s TUI/HTTP toast, no session chat pollution.
  // "log" — plugin log only. "chat" — legacy ignored messages in the transcript.
  // Formatter warnings run only when format_on_edit is true or formatter.<lang> is set.
  // Checker warnings run only when validate_on_edit is "syntax"/"full" or checker.<lang> is set.
  // (There is no top-level "formatters" key — use format_on_edit / formatter / checker.)
  "configure_warnings_delivery": "toast",

  // Tools that are NOT registered. Every other AFT tool is registered:
  // read, write, edit, apply_patch, grep, glob, bash (plus the independent
  // bash_status/bash_watch/bash_write/bash_kill companions), aft_outline,
  // aft_zoom, aft_search, aft_callgraph, aft_inspect, aft_safety,
  // aft_conflicts, aft_delete, aft_move, ast_grep_search, ast_grep_replace.
  // Absent from the user config => ["aft_move", "aft_delete"]. An explicit list
  // replaces that default: [] enables both, ["aft_search"] disables only search.
  // Disabling a host name (read, grep, bash, ...) leaves the host's own tool.
  // Harness blocks and project config can only add names; a project cannot
  // disable aft_safety or a host tool slot. Unknown names are kept and
  // reported once per load. Pi/OMP have no apply_patch or glob tools.
  // In the CortexKit stack (runner sessions) AFT applies none of this list,
  // the built-in default included: the persona picks each session's tools.
  // The OpenCode and Pi plugins keep it.
  "disabled_tools": ["aft_move", "aft_delete"],

  // Background indexes. Each defaults on and builds independently of which
  // tools are registered. A project config can switch an index off but never
  // back on. Consumers (grep/glob, aft_search, aft_callgraph, ...) report an
  // off or building index instead of disappearing.
  "indexes": {
    // Trigram index for indexed grep/glob and the lexical aft_search lane.
    // With false, no text index is built, and grep and glob walk the folder.
    "trigram": true,
    // Semantic index for the semantic aft_search lane. The standalone backend
    // may download an ONNX runtime and model and use CPU.
    "semantic": true,
    // Persisted call-graph store for aft_callgraph and enrichment.
    "callgraph": true
  },

  // When project_root is exactly $HOME, every index is force-disabled because the
  // home directory is not treated as a project root.

  // Optional embedding-backend configuration for aft_search. If "backend" is omitted,
  // AFT uses Local AI Engine ("synapse") under CortexKit and "fastembed" (local ONNX)
  // in standalone mode. Other providers are "openai_compatible" (any /v1/embeddings
  // endpoint) and "ollama" (self-hosted at /api/embeddings).
  //
  // USER-only fields: "backend", "base_url", and "api_key" (project config cannot
  // inject these — strict-allowlist trust boundary). Project config can tune
  // "model", "query_instruction", "timeout_ms", "max_batch_size", "max_files",
  // and "max_input_tokens".
  //
  // Switching "backend", "model", or "base_url" deletes the persisted index and
  // rebuilds from scratch on next session start (necessary because dimensions and
  // semantic spaces differ across models). Rotating an API key does NOT trigger a rebuild.
  "semantic": {
    "backend": "fastembed",            // "fastembed" | "openai_compatible" | "ollama" | "synapse"
    "model": "all-MiniLM-L6-v2",       // model id; omit for Synapse's default embedding model
    "query_instruction": "auto",        // QUERY-only: "auto" (default), "off", or literal task text.
                                         // Auto applies Qwen3-Embedding's model-card retrieval task;
                                         // fastembed and other model families remain bare. This does not
                                         // change document vectors or trigger an index rebuild.
    // "base_url": "https://api.openai.com/v1",   // required for openai_compatible / ollama
    // "base_url": "{env:EMBEDDING_BASE_URL}/v1", // environment variable in a URL
    // "api_key": "{vault:apikey:openai}",         // CortexKit: vault reference (not the key)
    // "api_key": "{env:OPENAI_API_KEY}",         // standalone only: environment variable reference
    "timeout_ms": 25000,                // INDEX BUILD request floor. HTTP batch deadlines scale with
                                         // batch size and a successful wall-time-per-item EMA (25% new,
                                         // 75% prior) with 2x safety. Before the first success, the
                                         // deadline is max(timeout_ms, timeout_ms * batch_size / 16).
                                         // A timed-out batch halves immediately; only a one-item timeout
                                         // at this base floor is treated as backend-down evidence.
    "query_timeout_ms": 3000,           // per-request timeout for interactive QUERY embeds (500-30000).
                                        // Raise for slow providers; on timeout, search degrades to
                                        // lexical for that query instead of failing.
    "max_batch_size": 64,               // maximum adaptive build batch size. Timeout halves the active
                                         // size; two successes at that size allow doubling toward this max.
                                         // With the default max 64 and no successful latency sample, a
                                         // never-answering backend reaches the one-item verdict within 11
                                         // timeout_ms floors (275 s), plus scheduler overhead.
    "max_files": 20000,                 // most files embedded (default 20000): a limit on embedding
                                         // cost; files past it are not embedded. Raise for remote backends
    // "max_input_tokens": 512          // advanced: per-row token budget for remote backends; widens the
                                        // symbol-body slice each chunk embeds (default keeps the 512-safe
                                        // caps; fastembed ignores it). Changing it rebuilds the index.
                                        // Measured 2026-09: longer bodies did not improve retrieval.
  },

  // Outside the project a Fonso reads without asking and asks before a change
  // ("ask_to_change", the default). Use "ask" to ask before reading too, or
  // choose "allow" or "refuse". A setting change counts at once for new calls.
  // An existing grant can still permit access, and other safety checks still
  // apply: file tools never open your login files. Set this in user config only.
  "file_access": { "outside_project": "ask_to_change" },

  "pi": {
    // Plain Pi: ask in Pi's own terminal UI before an AFT tool reaches a path
    // outside the project. Default: true. Off, outside access is allowed
    // without asking. Print, JSON and RPC sessions have no screen to ask on
    // and never ask. Credentials, AFT's data folder, `sandbox.read_deny` and
    // `file_access.outside_project: refuse` refuse either way. Only user config can
    // turn it off; a project config may only turn it on. Not used on OMP,
    // where OMP's own `tools.approvalMode` decides: AFT reports a call that
    // names an outside path as the "exec" tier there.
    "external_access_ask": true
  },

  // OpenCode plugin only. When true, the auto-update hook installs newer
  // @cortexkit/aft-opencode versions automatically when your OpenCode plugin
  // entry is unpinned (no version, or a `latest` tag). When false, the hook still
  // notifies you that an update is available but does not install it. Local-dev
  // (file://) and pinned (@x.y.z) installs always notify-only regardless of this
  // setting. `aft setup` and `aft doctor --fix` write a pinned entry matching the
  // CLI version, so update by running `npx @cortexkit/aft@latest doctor --fix`.
  // Default: true. USER-only — strict-allowlist trust boundary refuses to honor
  // this field from project-level config to prevent hostile repos from silently
  // suppressing security updates.
  "auto_update": true,

  // The table under "Built-in servers" below lists every built-in language
  // server. Add your own with `lsp.servers`. Disable any with `lsp.disabled`.
  "lsp": {
    "servers": {
      "tinymist": {
        "extensions": [".typ"],
        "binary": "tinymist",
        "args": [],
        "root_markers": [".git", "typst.toml"],
        "env": {                  // optional — extra env vars passed to the spawned server
          "TYPST_FONT_PATHS": "/usr/share/fonts"
        },
        "initialization_options": "{\"formatterMode\":\"typstyle\"}" // optional JSON text
      }
    },
    // Disable any registered server by id. IDs are case-insensitive. The
    // table under "Built-in servers" lists the built-in ids. Custom servers use
    // the key under `lsp.servers` (e.g. `tinymist`).
    "disabled": ["python"],
    "python": "ty"  // "auto" (default) | "pyright" | "ty"
  },

  // Bash runtime configuration (graduated from experimental.bash.* in v0.27.2).
  // Registration of `bash` and its companions is controlled by disabled_tools;
  // `bash.enabled: false` turns the runtime gate off: bash operations
  // (including the companions) report bash_disabled. Legacy `bash: false`
  // also turns off rewrite, compression, and background execution.
  "bash": {
    // Runtime gate. Default true.
    "enabled": true,

    // Fixed extra variables for every local shell command. A project's names
    // apply after settings approval or prior trust; a user value wins on the same
    // name. Per-call env and the command's own export override these.
    // Startup hooks, lookup roots, interpreter injectors and protected
    // variables are refused.
    "env": { "TZ": "UTC" },

    // User-tier only: bash.env names that also go to a runon job.
    "runon_env": ["TZ"],

    // Rewrite common shell commands (cat / grep / find / sed / ls / rg / cat >>)
    // to AFT tools. Adds a footer hint nudging the agent to call the AFT tool
    // directly next time. Default true.
    "rewrite": true,

    // Compress bash output via the five-tier compressor pipeline (specific Rust
    // compressors → output-shape sniffers → package-manager compressors → TOML
    // filters → generic ANSI-strip + dedup). Pass `compressed: false` on a single
    // bash call to opt out for that call. Default true.
    "compress": true,

    // Enable background bash via `bash({ background: true })` and PTY via
    // `bash({ pty: true })`. Completed-but-unread tasks surface on the next
    // foreground tool call as `bg_completions` and via an automatic reminder.
    // Default true.
    "background": true,

    // Allow subagents to run background bash. When false, `background: true`
    // is converted to a foreground call that blocks until the command
    // finishes, at most `worker_wait_max_ms` (after which the command moves to
    // the background and the subagent is told how to keep waiting), and an
    // async `bash_watch` becomes a sync wait of up to `worker_wait_max_ms`.
    // Default true because workers are
    // multi-turn and use bash_watch to wait. OpenCode applies it to sessions
    // with a parent session; Pi applies it to headless runs (`pi -p`,
    // `--mode json`) and to processes started with MAGIC_CONTEXT_PI_SUBAGENT=1,
    // where `pty: true` is then refused.
    "subagent_background": true,

    // How long a foreground bash call blocks before auto-promoting the task
    // to the background. Minimum 5000; lower values are clamped up. Default 15000.
    "foreground_wait_window_ms": 15000,

    // Pi-only fallback for older Pi versions that cannot report whether its
    // optional default PowerShell tool is enabled. OpenCode never registers it.
    "powershell_tool": false,

    // Whether any new message (typed, or one such as a subagent's completion)
    // detaches a blocking `wait: true` bash call to the background and ends a
    // waiting `bash_watch`. Default true. Set false to keep both blocking
    // through such messages; even then, a message containing `&detach` forces the
    // detach (the token is stripped before the model sees the message).
    "detach_on_user_message": true,

    // OpenCode 2 only. When AFT cannot read a shell command, compare its text
    // with your permission rules instead of always asking. Default false.
    // User config only. See "Shell commands AFT cannot read" for what you give up.
    "match_unreadable_text": false,
    // Read-only schema trailers after missing-table/column errors. Default true;
    // user and project tiers. SQLite on Unix; literal paths, a leading `~`,
    // or an in-command `VAR=value` assignment referenced as `$VAR` (no globs,
    // command substitution or memory databases; file: URIs require mode=ro,
    // and startup -cmd/ -init flags are skipped because they may change
    // the connection).
    // Finished commands only, including
    // background completions, independent of compression. Probe: same launch
    // sandbox, 1.5s timeout, 256 KiB output cap; trailer: 2 KiB with omissions.
    "db_schema_hints": true,
    "changed_files": "off",

    // Maximum time a synchronous bash_watch call may wait. Defaults to 120000ms;
    // values outside 1000..=1800000 are clamped with a warning. Sync waits are
    // intended for a short remaining wait; to restore the old 30-minute cap,
    // set this to 1800000 in the user or project config.
    "watch_sync_max_ms": 120000,

    // How long a delegated (subagent) session waits on one command before
    // control returns to it (a bash_watch without a timeout, or a blocking
    // bash call). The command keeps running in the background. Default
    // 1800000 (30 minutes); values below 60000 are a config error.
    "worker_wait_max_ms": 1800000,

    // "low" lets builds, tests and other local commands give way to your own apps,
    // so those stay quick. On macOS, lowered commands get only some of the processor
    // cores, also while the others are idle, so large builds take several times as
    // long. Default "normal". User config only; applies to every command started
    // afterwards.
    "priority": "normal",

    // Linux daemon scopes are on by default. User config can disable them.
    // Standalone mode, PTY tasks, and native-sandbox launches do not use them.
    "linux_scope": true,
    // User-only scope ceiling without an explicit timeout (seconds).
    // Range: 1 through 4294967295. Default 86400 (24 hours).
    // A new worker wait does not extend it.
    "linux_scope_max_runtime_secs": 86400
  },

  // aft_inspect codebase-health scanner.
  "inspect": {
    "enabled": true,              // runtime switch; false makes aft_inspect report inspect_disabled
    // Blocking LSP diagnostics deadline. Default 120000; values clamp to
    // 10000..600000. User config sets the baseline; project config may raise
    // it but cannot lower it, so a repository cannot silently reduce another
    // consumer's diagnostic completeness.
    "diagnostics_timeout_ms": 120000,
    // Computation switches, all true by default. Projects can turn categories
    // off, never restore a category the user turned off. Applies live.
    "categories": {
      "diagnostics": true, "todos": true, "dead_code": true,
      "unused_exports": true, "duplicates": true, "cycles": true,
      "complexity": true
    },
    "duplicates": {
      // Intentional mirror pairs, matched against project-root-relative
      // forward-slash paths. Groups fully spanning one pair are suppressed but
      // still counted in the duplicates summary.
      "expected_mirrors": [{ "source": "plugin/**", "mirror": "pi-plugin/**" }]
    }
  },

  // Idle reclamation. User and project tiers, each setting only the keys it
  // names. Values outside the documented ranges are clamped with a warning;
  // non-integers are dropped with a warning. Reclaimed indexes rebuild on the
  // next request.
  "idle": {
    // Minutes without tool traffic before an unbound root's artifacts are
    // evicted. Default 30; clamped to 5..=30.
    "root_ttl_minutes": 30,
    // Hours without use after which a checkout counts as idle: its index
    // leaves memory and disk, and the next use builds it again. Projects with an
    // open session and folders in index.roots are kept. Default 168 (7 days);
    // clamped to 1..=8760. Replaces views.idle_checkout_hours. Applies live.
    "checkout_hours": 168
  },

  // Automatic undo snapshots. Existing-file mutations larger than 64 MiB and
  // every mutation under an OS temporary directory proceed without an undo
  // snapshot and report why undo is unavailable.
  "backup": {
    // User-only master switch and per-file history depth.
    "enabled": true,
    "max_depth": 20,
    // Maximum existing-file size captured for undo, in bytes. Default 64 MiB.
    // User and project tiers may set this value; project config wins. Explicit
    // larger values are honored. Set 0 to disable automatic snapshots.
    "max_file_size": 67108864
  },

  // Shell profiles by role; untrusted routes always use strict.
  "sandbox": {
    "profile": { "worker": "standard", "head": "off" },
    // Additional strict-profile writable roots. User config only.
    "write_allow": [],
    // Folders that commands may not change at credentials and standard, for
    // example the folder with all your projects. At most 64. User config only.
    "write_deny": [],
    // Additional paths to hide from sandboxed commands.
    "read_deny": []
  },

  // Remote runs requested per bash call with `runon` (subc mode). Default: off.
  "remote_exec": {
    // User config only; a project config may set false to turn them off.
    "enabled": false,
    // The runner demand a `runon` call without specifics runs under. Linux accepts ,net or ,offline. User config only.
    "default_demand": "linux"
  },

  "experimental": {
    // Use the experimental Astral `ty` Python type checker.
    // Implied when `lsp.python === "ty"`.
    "lsp_ty": false
  },

  // User-only GitHub integration gates.
  "github": {
    "shim": true,    // Govern gh in every repository. Leave it out to govern only where a bot is connected.
    "read": false,   // Enable issue:// and pr:// reads, outlines, and zooms.
    "write": false   // Create and edit conversation comments (implies read).
  },


  // Git co-authorship for commits made by AFT-spawned agent children.
  // "off" (default) | "auto" | an explicit "Name <email>" identity.
  // User and project tiers are accepted; normal project-over-user precedence applies.
    "git": {
      "co_author": "off"
    }
  }
```

On Pi versions that expose the live default-tool registry, AFT registers `powershell` only when Pi has enabled its optional built-in tool. If that registry is unavailable, set `bash.powershell_tool` to `true` to mirror Pi's setting explicitly. The default is `false`; this key does not register a tool on OpenCode.

AFT auto-detects the formatter and checker from project config files (`biome.json` → biome,
`.oxfmtrc.json` / `.oxfmtrc.jsonc` / `oxfmt.config.ts` → oxfmt, `.prettierrc` → prettier,
`Cargo.toml` → rustfmt, `pyproject.toml` → ruff/black, `go.mod` → goimports). Local tool binaries
(biome, oxfmt, prettier, tsc, pyright) are discovered in
`node_modules/.bin` before falling back to the system PATH. You only need per-language overrides
if auto-detection picks the wrong tool or you want to pin a specific formatter.

### Hashline edit mode

Set `edit_mode` to `"hashline"` to make `edit` accept exactly `{ "patch": "..." }` and to render text reads with snapshot tags used by those patches. Other tools, including `write` and `apply_patch`, keep their existing schemas and behavior. The setting defaults to `"default"`; it is accepted in both user and project config, with ordinary project-over-user precedence. An unknown value emits a configure warning and falls back to `"default"`.

See the [Hashline patch grammar](hashline.md) for section headers, addresses, operations, and tag freshness rules.

A hashline mutation attempts to register every affected path before changing files. An actual backup error still fails the edit before mutation. Policy skips for an oversized file or an OS temporary path allow the edit to proceed, and the response states that undo is unavailable for that change.

Hashline mode needs both the `read` and `edit` tools. If `disabled_tools` removes either, AFT keeps the ordinary edit/read behavior for the registered tools and emits exactly one configure-time warning per load: `hashline_read_disabled` when `read` is disabled (it takes precedence), otherwise `hashline_edit_disabled`. No other tool is unregistered.

## Search reranking

`search.rerank` lets a model reorder the top `aft_search` results. It defaults to Local AI Engine (`synapse`) under CortexKit and `off` in standalone mode.

```jsonc
{
  "search": {
    "rerank": {
      "backend": "off",          // "off" | "onnx" | "remote" | "synapse"
      // "model": "...",           // onnx: bge-reranker-base (default), bge-reranker-v2-m3,
                                  //   jina-reranker-v1-turbo or gte-reranker-modernbert-base.
                                  // remote: required; synapse: omit for its default reranking model.
      // "endpoint": "https://host/v1",   // remote only: base URL; AFT appends /rerank
      // "endpoint": "{env:RERANK_BASE_URL}/v1", // environment variable in a URL
      // "api_key": "{vault:apikey:voyage}", // remote on CortexKit: vault reference (not the key)
      // "api_key": "{env:RERANK_API_KEY}",  // remote in standalone: environment variable reference
      "top_n": 20,                // results reranked per search (default 20, at most 200; the
                                  //   backend caps it too: 64 for onnx, 20 for remote and synapse)
      "timeout_ms": 1500          // budget per search (default 1500, clamped to 50..15000)
    }
  }
}
```

What gets reranked:

- **Prose questions only.** A query that is wholly an identifier, a path, a regex, an error code or one quoted literal is not reranked; it keeps the fused order and its response carries no rerank note. Mixed queries (prose words around an identifier) are reranked.
- **Exact matches keep their order.** Results with exact evidence keep the engine's order and positions; only the first `top_n` non-exact results of the first result block are reordered, and only among the positions they already held. Results below them are untouched.
- Each candidate is scored as `path:line`, a name line (the symbol's name, or for a whole-file result the query's identifier found in the file, else the file name), and up to about 1 KB of its text.
- Scoring never blocks a search. While a backend is still being built, or when it times out, is busy or fails, the search keeps the fused order and appends `(rerank skipped: <reason>)` to the response. The first outcome for a result list (an order or a skip) is reused for every later page of that list, so pages never repeat or lose results.

**Trust boundary:** `search.rerank` is user config. A project config may only set `"backend": "off"`; any other project-tier rerank key, including `backend` set to something else, `model`, `endpoint`, `api_key`, `top_n` and `timeout_ms`, is dropped with a configuration warning. The same applies to a project `harnesses.<name>.search` block. A repository can turn reranking off for itself, but it cannot turn it on or point it at a server.

Under CortexKit, use a `{vault:<credential id>}` reference in user config for `semantic.api_key` and `search.rerank.api_key`. AFT declares read access to the vault's embedding-provider group; keys in that group work with no extra grant. AFT refuses literal keys in both settings. It reads vault keys ahead of use and refreshes them every five minutes. If the embedding key is unavailable, meaning search falls back to word matches. If the reranking key is unavailable, search keeps the original result order.

In standalone mode, including standalone OpenCode and Pi, use `{env:NAME}` in these API key settings instead. In either mode, `semantic.base_url` and `search.rerank.endpoint` accept `{env:NAME}` as the whole value or as part of the URL. `NAME` must match `[A-Za-z_][A-Za-z0-9_]*`; file references, nested references and defaults are not supported. If a variable is missing or empty, AFT warns and treats the setting as unset. Run `aft doctor --fix` to migrate an existing `api_key_env` setting.

Backends:

- **`synapse`** runs the model in CortexKit Synapse. It needs AFT running under the CortexKit daemon with Synapse registered; otherwise the backend reports itself unavailable and searches keep their original result order. Set `model` to override Synapse's default reranking model. AFT estimates tokens at 2.5 bytes per token and shortens candidate bodies to a common byte limit when needed to fit Synapse's 8,192-token call budget. The budget includes the query and three special tokens for each candidate. AFT keeps each candidate's path and name lines whole. If the query and those lines alone exceed the budget, AFT skips reranking without calling Synapse.
- **`onnx`** runs a pinned model locally through ONNX Runtime. The model is downloaded and hash-checked in the background on first use (about 0.15 to 2.3 GB depending on the model), and searches are not reranked until it is loaded. It is CPU-heavy: about 2 s and several CPU-seconds per reranked search on a laptop, more when the machine is busy, so it suits idle machines. With the default `timeout_ms` a busy CPU often skips instead of reranking.
- **`remote`** calls a Cohere-style `POST <endpoint>/rerank` (`model`, `query`, `documents`, `top_n` in; `results[{index, relevance_score}]` out, scores in [0, 1]). This works with OpenRouter, Voyage, Cohere and other compatible services, and with a Hugging Face TEI server when the endpoint carries the `tei+` prefix (`tei+http://host:8080`). At most 20 candidates are sent per search. Redirects are refused, and errors never include the key or response bodies.

See [Synapse search backends](synapse-search-backends.md) for the wire details of `remote` and `synapse`.

## Reading at a git revision

`revision_reads: true` adds an optional `ref` argument to `read`, `aft_outline` and `aft_zoom`
that reads a file as it is at a git revision (a branch, tag, SHA, or a form like `HEAD~2`)
straight from the repository's object store. It defaults to `false`. While it is off the
argument appears in no tool schema or description, and a call that passes it anyway is refused
with `revision_reads_disabled`. User and project configs both accept the key, with the usual
project-over-user precedence: the feature grants nothing beyond what the read permission rules
already allow, because the path is checked exactly like a working-tree read.

The content never comes from the working tree, and AFT runs no git command that writes the
working tree, the index or HEAD. Each call resolves the revision once and names the commit in
its reply. See [Reading at a git revision](tools.md#reading-at-a-git-revision-ref) for the
argument's behavior.

## GitHub integration

The user-only `github` block controls the AFT GitHub integrations. `read` and `write` default to `false`. Without `shim`, agents write as a bot in the repositories that have one, and `gh` works as usual everywhere else ([details](gh-shim.md#without-a-setting)). `github.shim: true` applies [governed GitHub routing](gh-shim.md) to every repository, so bot commands are refused where no bot is connected, and every write while Service Connections isn't there to say which repositories have one. With `github.shim: false`, AFT never puts the shim on agent shells' `PATH`; commands use the real `gh` under your login. GitHub capabilities never unregister host tools. Project `github` blocks are ignored with a configuration warning because repositories cannot grant themselves network-backed capabilities or vary host-wide tool descriptions.

```jsonc
{
  "github": {
    "shim": true,
    "read": true,
    "write": false
  }
}
```

`github.write: true` implies read: with `github.read` absent or `false`, read is still enabled and a warning names both keys. This prevents edits from addressing a comment ordinal the agent cannot inspect. Untrusted MCP and forced-restrict binds treat every GitHub integration as disabled regardless of user configuration.

AFT maintains `<storage_root>/shims/gh` (or `gh.exe` on Windows, [details](gh-shim.md#gh-on-windows)) and prepends that directory only to governed child processes. The shim routes eligible commands through the existing command list, identity, classification, and refusal path before calling the first real `gh` later on `PATH`; the operator's shell startup files and terminal `PATH` are never changed. The advanced `gh_shim.binary_path` setting still selects an absolute development or deployed AFT image; a `gh_shim` block containing only `binary_path` loads normally. The retired `gh_read` block and the `gh_shim.enabled` leaf are refused with `removed_config_key:gh_read; run npx @cortexkit/aft doctor --fix` and `removed_config_key:gh_shim.enabled; run npx @cortexkit/aft doctor --fix`; the whole configuration is then not used until `npx @cortexkit/aft doctor --fix` rewrites them to `github.read` and `github.shim`.

When reads are enabled, `read`, `aft_outline`, and `aft_zoom` accept `issue://NUMBER` and `pr://NUMBER`, including `issue://OWNER/REPO/NUMBER` and `pr://OWNER/REPO/NUMBER`. When writes are enabled, `write` on a base resource publishes a conversation comment after the host's edit-class permission prompt displays the exact body. `edit` accepts only an `edits[]` find/replace request on `issue://.../comments/K` or `pr://.../comments/K`; it fetches the live body, applies the normal matcher, and then attempts an id-addressed edit through the governed shim. Review-thread comments are not supported. GitHub comment mutations do not create aft_safety snapshots and cannot be undone through aft_safety.

Every enabled GitHub resource read fetches live data; a prior read never satisfies a later request by itself. Successful live renders are retained only as a fallback copy, scoped to the resolved resource and authentication identity. If a live fetch fails and that copy exists, AFT returns it with this exact first-line disclosure before the rendered document:

```text
[cached copy from <ISO8601 UTC>; live fetch failed: <short reason>]
```

If no fallback copy exists, the live-fetch error is returned unchanged. Successful structured `gh` mutations invalidate matching fallback copies, and concurrent reads of the same resource share one in-flight live fetch.

## OpenCode read rules and search permissions

On OpenCode 1 and 2, `read` permission rules govern `read`, `aft_outline` and
`aft_zoom`. Outline and zoom ask for each file whose content they return, including
files read at a git revision. A single denied file is refused; batches leave out
denied entries and report their permission errors while returning allowed entries.
URL targets do not use file-read permission.

`grep` and `aft_search` are governed by their own permissions. They can return
matched lines from files denied by a `read` rule. Use path restrictions or deny
rules on the search tools to keep secrets out of results; do not rely on a `read`
deny to hide a file from search.

## OpenCode 2 permission prompts

When OpenCode 2's rules resolve a tool call to "ask", AFT calls the host's in-process `permission.assert` and waits for its answer. Configured allow/deny decisions keep their fast path; edit requests still carry `metadata.diff` for the built-in diff view. Denials and feedback are returned as permission failures; rejecting without feedback ends the current step.

**OpenCode 2.0.29 or newer is required.** A V2 context without `permission.assert` is refused at startup rather than silently losing permission-gated tools. Prompts work without HTTP discovery or a readable server password, including standalone hosts and passwordless `opencode serve` launches.

The removed `opencode.server_url` and `opencode.server_password_env` settings now fail configuration loading with `removed_config_key`. Run `npx @cortexkit/aft doctor --fix` to remove them; no replacement setting is needed.

### Shell commands AFT cannot read

Some shell commands contain a part that AFT cannot read, for example a variable or a command substitution. If you have a `deny` or `ask` rule for shell commands, AFT asks you about each of these commands, also when your rules allow all other commands. It asks because a denied command can hide in the part that it cannot read. Commands for a build server (`runon`) follow the same rules.

With only `allow` rules, AFT asks in two cases:

- **OpenCode 2 before 2.4.4:** AFT asks about each of these commands, whatever your rules are. A managed policy of your organization can deny shell commands, these versions do not check it for a command that AFT cannot read, and AFT cannot find out if there is such a policy. Update OpenCode to stop these questions.
- **AFT cannot get your rules from OpenCode 2:** it then asks to be safe.

OpenCode 1 also asks if you have a `deny` or `ask` rule for shell commands, but it cannot ask when another rule, such as `"*": "allow"`, allows the command first. AFT then does not run the command, and tells the agent which part it cannot read. To get the question, add a rule for `unreadable` as the last one. With `"allow"` in place of `"ask"`, these commands run without a question:

```jsonc
"permission": {
  "bash": { "*": "allow", "git stash *": "deny", "unreadable *": "ask" }
}
```

An agent that works alone can stop on many of these questions. In OpenCode 2, `bash.match_unreadable_text: true` makes AFT compare the text of the command with your rules instead:

- A rule is compared with each line of the command and with the text from each position where a program can start: after a separator such as `;` or `&&`, in a substitution, after a wrapper such as `env`, `timeout` or `sudo`, and in a quoted script such as the text of `bash -c`. AFT also compares forms without the folder of a program, without Git options before the subcommand, and without redirects.
- For each text, the last rule that matches decides, as for all commands. Of these results, the strictest counts: `deny` refuses the command, and `ask` gives the question. A text that no rule matches also gives the question.
- The request also contains `*`, which only a rule for all commands matches. An agent that has only narrow `allow` rules, such as `git status *`, thus still gets the question. If its rules deny all other commands, the command is refused.
- For the command, AFT gives OpenCode nothing to save, so the answer is for this command only.
- If AFT knows a folder outside the project that the command uses, it first sends an `external_directory` request for it. If your rules refuse the folder, the command does not run. You can save the answer to this question, but not for a folder of a process such as `/proc/self/cwd`, because each process finds another folder there.
- From a line that it cannot read, AFT knows only absolute paths, paths in your home folder, the working folder, and a path such as `../other/a` until the command changes the folder. `cd sub && X=1 cat ../../other/a` and `rm -rf "$DIR"` thus give no question for a folder. If a path starts outside the project but its end is not known, such as `/srv/$name`, AFT asks you about the command.
- AFT asks you, as without the setting, when it cannot tell what a part of the command is or which folders it uses. Examples are quotes that it cannot follow, `eval`, `trap`, a shell that reads its script from a here-document or a pipe, `bash -c` with a variable in its script, and a function that replaces a program such as `ls`.
- A very long command, or a command with many scripts in scripts, can take too much time to compare. AFT then also asks you.

**What you give up:** this is a comparison of text. **A denied command that is built from variables, or read from a file, can run without a question.** With a rule that denies `git stash *` and allows all other commands, `x=stash; git $x` and `bash "$script"` run, although they can start `git stash`. A command can also use a folder outside the project without a question. Leave the setting off if you rely on a `deny` rule to stop such commands.

Some other commands can also start `git stash` without a question, for example:

- a program in a variable that a different program reads: `EDITOR='git stash' git commit $x`
- a program with its folder after a program that AFT does not know: `strace /usr/bin/git stash $x`. The text keeps `/usr/bin/git`, so a rule for `git stash *` does not match it.
- a script that touches its option: `git rebase --exec='git stash' $x`
- words that another program or a variable gives: `echo stash | xargs git $x`, `$(which git) stash`, `git $options stash`

AFT leaves out text that no program in the command runs, such as a comment, the words of a `grep` search, or a Python script in a here-document. A Python script can start a denied command itself. This comparison does not find that.

A here-document can also write a text file, for example `cat > notes.md <<'E'`. AFT leaves out this text only when each program that the command starts is on a short list of programs that do not run a file, such as `ls`, `wc` or `git add`. With a different program in the command, AFT compares the text of the file also.

A rule that starts with `*` applies to all text that AFT leaves out.

The comparison can also refuse a command that only contains the text of a denied command, for example in a quoted string.

The setting is off by default. Only your user config can turn it on; AFT ignores it in a project config and reports that. It applies to OpenCode 2 and to commands on this machine. For commands that use `runon`, AFT asks as without the setting. The setting has no effect when the shell is PowerShell or CMD. AFT reads a change of the config file without a restart.

A managed policy of your organization can deny some shell commands (rules that start with `shell:`). From OpenCode 2.4.4, OpenCode then still asks about a command that AFT cannot read. OpenCode before 2.4.4 does not do this. On these versions, the setting also applies when a managed policy denies some shell commands. A denied command that the text shows is still refused.

## OpenCode 2 background wakes over subc

With `subc.connection_file` set, background shell completions and pattern matches wake their owning OpenCode 2 session through a session-scoped subscription. Notifications remain unacknowledged until the host admits the wake.

- `subc.client_reaper`: Close the plugin's Subconscious routes to a checkout after two consecutive checks find the folder missing. Off by default.

After a Location reload or host restart, AFT restores subscriptions in the background for up to 20 of that Location directory's newest sessions whose last update was within 24 hours. Recovery is sequential and does not delay Location startup or inspect another workspace's sessions. Sessions outside that window or cap recover on their next tool call or prompt.

## OpenCode TUI preferences

The AFT sidebar and the OpenCode 2 prompt footer read their display settings from the `aft` entry of OpenCode's shared `tui-preferences.jsonc`, not from `aft.jsonc`. The file is `$OPENCODE_CONFIG_DIR/tui-preferences.jsonc` when that variable is set, otherwise `$XDG_CONFIG_HOME/opencode/tui-preferences.jsonc` (default `~/.config/opencode/tui-preferences.jsonc`); `OPENCODE_TUI_PREFERENCES_FILE` names a different file. Edits take effect while OpenCode is running, without a restart.

`footer` (default `true`) controls the AFT health line in the OpenCode 2 prompt footer (`AFT E0 W0 | T0`). Set it to `false` to remove the line; the sidebar and `/aft-status` are unaffected. A value other than `true` or `false` is ignored and the line stays on. OpenCode 1 has no AFT footer line, so the key has no effect there.

```jsonc
{
  "aft": { "footer": false }
}
```

## Git co-authorship

`git.co_author` controls commit attribution for AFT-spawned agent children. `"off"` is the default, `"auto"` uses the committing agent's GitHub identity from Entorhinal (the agent a worker acts on behalf of for worker shells), and an explicit `"Name <email>"` value is used verbatim. Auto attribution does not require the `gh` shim. AFT caches each identity for ten minutes and refreshes it in the background. The first shell waits up to one second; without an identity or an answer by then, it gets no trailer. AFT sets its hook configuration in child-only `GIT_CONFIG_*` variables and does not edit global or repository Git configuration.

With Git 2.54 or newer, AFT registers `hook.aft-managed-co-author` for `prepare-commit-msg`. Git runs it before the directory hook so the latter can see and validate the trailer. Git chooses and runs all directory hooks itself, including hooks from a worktree's `core.hooksPath`. `git -c core.hooksPath=…` still changes which directory Git uses; it does not disable AFT's configured hook. To skip AFT's step for a single command, use `git -c hook.aft-managed-co-author.enabled=false commit …` on Git versions that support that override.

With an older or unknown Git version, AFT still sets `core.hooksPath` to its dispatcher directory. The dispatchers forward arguments, stdin, and exit status to the repository hook and add attribution before forwarding `prepare-commit-msg`. They can also find hooks in `.githooks` when no `core.hooksPath` is set and no default hook exists, a fallback that native Git does not provide. Managed scripts live under `<aft-cache>/git-hooks/`, where `<aft-cache>` is `AFT_CACHE_DIR` when set, otherwise `%LOCALAPPDATA%\aft` on Windows and `$XDG_CACHE_HOME/aft` or `~/.cache/aft` elsewhere. If no cache location is known, AFT uses the storage root instead. Project config may override the attribution setting because attribution is not a trust boundary.

## Project environment in agent shells (`shell.env_provider`)

By default, agent shells get the environment AFT itself started with, so a project's pinned tool versions (from mise, direnv or similar) don't apply. `shell.env_provider` asks a provider for each project's environment before a shell command starts:

```jsonc
// ~/.config/cortexkit/aft.jsonc
{ "shell": { "env_provider": { "kind": "mise" } } }
```

- `kind`: `mise` (runs `mise env --json`), `direnv` (runs `direnv export json`; not supported on Windows) or `custom`.
- `command`: the provider's argument list. Optional for `mise` and `direnv`, required for `custom`.
- `timeout_ms`: 100 to 10000, default 2000. The provider also has to fit in the time a bash call allows for starting its command: when less than `timeout_ms` of that is left, the provider gets what is left minus one second.
- `watch` (`custom` only): file names whose change makes AFT ask the provider again. A custom provider with no watch files runs before every command.

The provider runs in the command's working directory, inside the same sandbox as the command. It must print one JSON object of string values, in UTF-8 and at most 256 KiB. A value of `null` removes that variable. `PATH` may be replaced. Names AFT never accepts from user configuration are silently dropped: loader variables (`LD_*`, `DYLD_*`), shell start-up variables (`BASH_ENV`, `ENV`, `IFS`, `SHELLOPTS`, `BASHOPTS`, `BASH_FUNC_*`), `GIT_CONFIG*`, and CortexKit and AFT control variables.

AFT caches each answer per working directory and starting environment. It asks again when a watched file changes, checking every parent folder of the working directory. For `mise` these are `mise.toml`, `.mise.toml`, `mise.local.toml`, `.mise.local.toml`, `.tool-versions`, `.config/mise.toml`, `.config/mise/config.toml`, `.mise/config.toml` and `mise/config.toml`; for `direnv`, `.envrc` and `.env`.

If the provider fails, times out or prints something AFT can't use, the command still runs, with AFT's default environment, and its output starts with one line naming the reason:

```text
Project environment not loaded (<reason>); this command used AFT's default PATH.
```

The setting is honored only in user config; a project config can't select a provider, because the provider runs a command. Changes apply to the next command without a restart. Commands run on a build server (`runon`) don't use it. Omit the setting to keep today's environment exactly.

## Remote runs

`remote_exec.enabled` is the single user switch for whole-line `runon` and defaults to false. The retired `bash.runon_enabled` key is translated with a notice: an explicit false keeps remote runs off by setting `remote_exec.enabled: false`, and true leaves that setting unchanged; then the old key is removed. An absent old key already uses the current one-switch configuration. AFT rewrites the user file with its existing comment-preserving migration and backup, including each first-level harness block independently. Project files are not rewritten; their retired key is dropped with a notice.

When OpenCode and Pi use AFT through the CortexKit service on macOS, Linux, or Windows, `remote_exec.enabled: true` in your user config adds the `runon` argument to Bash. A call with `runon: "linux"` runs its whole command line on the remote Linux build server instead of this machine; `windows` and `macos` name the other build machines (see [bash](tools.md#bash)). Standalone NDJSON sessions never register the parameter, even with this setting enabled. Remote-build guidance is shown only alongside an available parameter; default catalogs show neither. Provider availability is checked at call time, and a missing provider is refused by name without a local run. Nothing runs remotely unless a call asks for it. `remote_exec.default_demand` names the runner demand a `runon` call without specifics runs under; it never makes a call remote by itself.

`remote_exec.enabled` and `remote_exec.default_demand` are user-only. A project config may set `remote_exec.enabled: false` to turn remote runs off for that project, and then a `runon` call there is refused with `remote runs are off for this project`; a project value of `true`, or any `default_demand`, is ignored with a warning. The enabled switch is live; plugins refresh their tool registration when it changes. Broca workers additionally need their persisted plan's `remote_exec.enabled` to be true. Turning whole-line `runon` off does not stop deployed worker plans' enabled `commands` prefix routing.

## Saved folder access

With the default `file_access.outside_project: ask_to_change`, a Fonso's file tools read outside the project without asking and ask before writing, moving or deleting files there. On Windows, a network folder still asks the first time, because opening it signs you in to that server. Workers still ask as before. In AFT 1.0, `ask_to_change` also lets your own OpenCode or Pi chat read outside the project through CortexKit, subject to your OpenCode permission rules. Standalone AFT and the old OpenCode, Pi and OMP plugins still treat `ask_to_change` as `ask`; their host's permission rules still apply. The setting does not open protected paths or give a Fonso permission to hand outside folders to a worker.

When a file tool needs permission, AFT asks through a folder-access card in the CortexKit apps. An answer you save there is kept for that agent or worker until its session ends. Under the daemon, the apps' Permissions pages list these saved answers (one row per folder per agent or worker) and can revoke them. A revoke takes effect at once: the next tool call needs the permission again if no other rule opens the folder, and shell commands still running with that folder in their sandbox are stopped and end as `killed (folder access revoked)`. Commands running on a build server (`runon`) work on a copy of the checkout outside this machine's sandbox and are not stopped. Grants saved before AFT recorded grant times show the time of the upgrade instead.

For a head agent's read or change, **Always allow** can offer a choice of eligible folders. The Git repository around the file is suggested if it is eligible; otherwise the suggestion is the file's folder. For a file under your home folder, the choices never include home itself. With older versions of Approvals or the app, the card offers only the suggested folder. A file directly in your home folder or in a system folder such as `/etc` still gets a file-only card. Saved permissions do not change the rules for protected files.

With `file_access.outside_project: ask`, head agents can use AFT's read-only tools without a folder-access card in the main checkout and linked worktrees of their own Git repository, in the folders that you approved for their project, and in the Rust library sources (Cargo's registry and Git checkouts, and the installed toolchains). They can also read and write their account's entries in the temporary folder, including in the shared `/tmp` and `/var/tmp` on Linux and macOS (`/private/tmp` and `/private/var/tmp` on macOS). AFT judges a link by where it leads. If a card remains for a file directly in a shared temporary folder, it can offer the whole folder. That answer can let the agent read another account's files where the operating system permits it, but not change them. It does not open other sessions' scratch folders, databases, hard-linked files, or special files; a search of the folder leaves them out.

With `ask`, when a project folder is no longer approved, its reads ask again within about a minute, or five minutes at the latest. Protected paths and `file_access.outside_project: refuse` still take precedence. None of these automatic allowances lets shell commands use a folder, or lets a head pass it on to a worker. Workers read the Rust library sources without a card, and nothing else in this list.

## Native command sandbox

`sandbox.profile` selects a shell profile by authenticated session role. Put user choices in `~/.config/cortexkit/aft.jsonc` (or the absolute XDG config location):

```jsonc
{
  "sandbox": {
    "profile": { "worker": "standard", "head": "credentials" }
  }
}
```

These are the defaults with the CortexKit service where it can offer sandbox escape approval. Without the CortexKit service, AFT starts at `off` for the main agent. Sessions authenticated as Alfonso workers use `worker`; heads, standalone invocations and other trusted sessions without that worker identity use `head`. Untrusted binds, including `mcp:*` and unverified principals, always use `strict`, even when both configured roles are `off`. A project may only harden a role (`off` < `credentials` < `standard` < `strict`), never loosen the user's choice. If a project sets only one role, the other stays unchanged. Project `read_deny` entries accumulate when AFT reads the project file itself, as in standalone mode; when Subconscious supplies the settings, it takes `read_deny` only from the user's settings. The user-only `write_allow` adds grants to `strict`, and exceptions inside `write_deny` folders to `credentials` and `standard`; it does not carve out exceptions to fixed denies. The user-only `write_deny` protects folders at `credentials` and `standard` (see [Protected folders](#protected-folders)). Live changes apply to new commands; running tasks keep their original profile.

`sandbox.close_cortexkit_data` defaults to `false`. Turn it on to restore the AFT 0.68.0 file-tool refusal for the whole CortexKit data folder, including files directly in it (`~/.local/share/cortexkit` or `$XDG_DATA_HOME/cortexkit`). A session can still read its own command output and saved tool output. Worker checkouts under `alfonso/worktrees`, the `staging` folder and, for its own sessions only, an agent's working folder `prefrontal/agents/<agent id>/workspace` keep their usual access rules. A project can turn the setting on but cannot override a user's `true`. Live changes apply to new file-tool calls; this setting does not change the shell sandbox.

- **`off`** installs no OS sandbox. AFT's file-tool permission asks still apply. Governed `gh`, Git co-author hooks and credential stripping are independent of the OS policy; Unix worker launches retain the short private task temporary directory even with this profile.
- **`credentials`** is allow-by-default on macOS. It blocks the credential sources and `sandbox.read_deny` paths below, protects `sandbox.write_deny` folders from changes, and limits worker signals. Other paths remain open: for example, a head can read CortexKit data and write to other checkouts. See the Linux and Windows limits below.
- **`standard`** replaces `relaxed`. It adds the fixed denies below to the macOS Credentials policy. Caches, `~/Library` outside protected paths, `/tmp`, `/var/folders`, other Mach services, network access, browsers, Xcode and other Unix sockets remain available. Shared compile servers such as sccache and configured rustc wrappers are allowed.
- **`strict`** retains the native jail: writes are limited to the project, private task temp, configured write grants and build caches. On macOS, protected names, their enclosing directory renames, and future Cargo credential filenames stay blocked inside writable roots. Authenticated Alfonso workers additionally get narrowly scoped shared Git metadata and operator-configured build-target grants. Their connections to shared sccache servers and their rustc wrappers remain blocked because a compile server could write outside that jail.

On Linux and macOS, the Locked (`strict`) head can read and run project Git hooks that its existing read policy permits, including hooks selected by `core.hooksPath`. This does not grant access to arbitrary external hook paths or override `sandbox.read_deny`, credential or private-store protections. Hook write rules are unchanged: macOS and Linux with bubblewrap protect hook paths, subject to the backend limits below. Direct Landlock cannot enforce a nested hook write deny inside a writable checkout.

Sandboxed commands receive `/private/tmp/aft-w-<uid>/<hex>` on macOS (`/tmp/aft-w-<uid>/<hex>` on Linux) through `TMPDIR`, `TMP` and `TEMP`. `<uid>` is the account's user id, so several people can use AFT on one computer. The `aft-w-<uid>` folder must be a real folder owned by that account with mode 0700. If something else already has the name, AFT refuses to run the command, and its log names the folder and its owner. The AFT-managed `gh` shim (the command wrapper that routes GitHub operations through AFT's permission checks) stays first on the command PATH, Git co-author hooks still run, and child environments do not inherit daemon credentials.

**Worker signals:** on macOS, worker commands in `credentials`, `standard` and `strict` can signal only processes that the same command started. On Linux, the limit is enforced only when the kernel supports Landlock signal scoping (ABI 6 or newer); older kernels do not enforce it, and the command reports `signal_scope=not_enforced`. To stop a process from an earlier command, use `bash_kill`. On macOS a `kill -0` existence check of any process still works. On Linux kernels that enforce the limit, Landlock has no exception for it, so `kill -0` of a process outside the command fails with `EPERM`. That error still means the process exists; only `ESRCH` means it is gone.

**Worker `gh` fence:** strict Linux/macOS and standard macOS worker shells deny a canary under the account home returned by the password database, and under the daemon's `HOME` when its canonical path differs. Launch refuses if the password-database account home cannot be resolved or its canary cannot be prepared, a grant overlaps a canary, or any canary remains readable after sandbox application. Head shells retain read access to both canaries. macOS permits only marker/ancestor metadata for the probe, not data reads or writes.

On Linux, `standard` with bubblewrap uses a per-user anchor under `/tmp` instead of writing to either home. The launcher refuses an unsafe anchor or one not denied on a read-only mount. The shim can find that marker even when the worker clears its environment.

**No proven fence on `off`, `credentials`, standard Linux without bubblewrap, or Windows.** These modes report `operator gh fence: unenforced` for workers. The worker markers in the child environment still let the shim refuse native `gh`, but clearing the environment can remove that protection. Do not treat these modes as an environment-proof worker boundary. An outer sandbox alone does not identify a worker. If it also denies a home-based canary, the shim may mistake that denial for a worker launch.

The canary governs dispatch through the shim only. Running the upstream `gh` binary directly bypasses the shim. Credential files, environment tokens, keychain services, and requests to launch commands through host services (for example, launchd or systemd) require independent sandbox policies.

On macOS, `credentials`, `standard` and `strict` protect the credential files listed below and `sandbox.read_deny` paths from reads, writes and enclosing-directory renames. On Linux, enforcement depends on the backend, as described below. The credential floor covers both the daemon's `HOME` and the password-database account home. GitHub config denies cover each home's `.config/gh` and configured `GH_CONFIG_DIR` and `XDG_CONFIG_HOME/gh` paths; defaults remain protected when overrides are set. SSH, cloud CLI, GnuPG, netrc, Git credential-store, Docker, npm, PyPI, Kubernetes and Cargo credential paths follow the same home handling. Relative overrides resolve from the checkout, and both symlink aliases and targets are protected. Failure to resolve the password-database home or a credential path, or to inspect an existing Cargo credential directory, refuses the launch rather than silently dropping part of the floor.

**File tools and the same logins:** AFT's file tools refuse every login file and folder in the list below, for reading and for writing, and search tools leave them out. This also counts at the level `off`, with `file_access.outside_project: allow`, with a saved permission, and through links and hard links. File tools follow the same settings as the sandbox: `GNUPGHOME`, `GH_CONFIG_DIR`, `CLOUDSDK_CONFIG`, `AZURE_CONFIG_DIR`, `AWS_CONFIG_FILE`, `AWS_SHARED_CREDENTIALS_FILE`, `DOCKER_CONFIG`, `KUBECONFIG`, `CARGO_HOME` and `XDG_CONFIG_HOME`. On macOS and Linux, they also refuse the socket in `SSH_AUTH_SOCK`. Only your own files count: a project's own `.npmrc`, `.netrc` or `.docker` folder stays open. So do the other files in `~/.docker`, `~/.kube` and `~/.cargo`, but file tools don't delete or move a folder that is the place of a login. Edit such a file yourself. A command that you approve to run outside the sandbox can still open the ones that it could before.

**macOS keychain and SSH agent:** `credentials`, `standard` and `strict` deny Mach lookups to `com.apple.SecurityServer` (file-based keychains), `com.apple.securityd.xpc` (data-protection keychain), and `com.apple.securityd.systemkeychain` (system keychain in recovery). Certificate trust (`trustd`) remains available for HTTPS. These profiles also deny connections to the operator's `SSH_AUTH_SOCK` pathname and its resolved target. They do not block other sockets in that directory or a separate per-call agent socket.

**macOS setuid limitation:** Seatbelt refuses to execute setuid tools such as `top`, even with an allow-default profile. `/bin/ps` is the one exception: AFT lets it start, and it then runs outside the sandbox, which `prlctl` and many scripts need. `ps` shows the arguments of every process, and the environment of your own ones. macOS lets a sandboxed command read your own processes' arguments and environment without `ps`, too, and no sandbox rule can stop that. So don't start a program with a password or key in its arguments or environment.

**Opening apps, files and links:** a sandboxed command can't open apps, files or links through the operating system, or have a desktop service start a program for it, because that program would run outside the sandbox. If a command needs this, run it with `escape_sandbox`. On Linux this protection needs bubblewrap, and AFT reports when it is missing.

### Sandbox escape

On macOS, Linux and Windows, a trusted local session with a command sandbox can use `bash`'s `escape_sandbox` argument to request that an exact command run outside the sandbox. AFT still checks the shell's ordinary permission asks first. In a session that cannot show those asks, the approval card also covers folders outside the project that the command names. If there is no matching saved approval, the person can approve the command once or decline it on a CortexKit approval card. The OpenCode and Pi plugins offer the argument only on macOS and Linux.

When the card offers **Always allow these programs for this project**, that choice saves the resolved executable paths for the project and any registered worktrees selected on the card. A later escape in one of those sessions runs without a card only when AFT can verify every program in the command and all are still covered. Newly added or detached worktrees are not covered. The list is shared by the project's heads and workers; you can't add entries to this list in settings. Untrusted sessions, remote runs (`runon`), and sessions without a sandbox do not use the list.

The card leaves this choice out when agents could change one of the programs, or a folder on your `PATH`, such as `~/.local/bin` or Homebrew's folder. A program could then start something that an agent put there. For `ssh` and Git, sign-in cards (`secrets.local.enabled`) avoid the question: the command stays in the sandbox and only the use of your key is asked for.

On macOS, sign-in cards for Git over HTTPS work with Apple's Git and, in the `credentials` and `standard` sandboxes or without a sandbox, with Git from Homebrew or Xcode. The `strict` sandbox still requires a Git installation the command cannot change. Git never receives the login: AFT's proxy sends it only for the approved address and action. In a sandboxed command, AFT uses a protected Git to read a saved login, falling back to Apple's Command Line Tools if needed. If no such Git is available, a login saved in the vault can still work.

A command authorized by the list starts its output with `sandbox escape: ran outside the sandbox (programs allowed for this project)`. It keeps AFT's prepared environment, task limits, and output capture, but the approved programs and anything they start run without the OS sandbox. Saved program approvals appear in the Permissions page. Revoking one stops future matches that relied on it; it does not kill a running command or remove other approvals.

### Approval at program start

A local main agent on macOS or Linux that can show approval cards can ask when a listed program starts by name. This runs only that program outside the sandbox, not the whole `bash` command. It doesn't apply to remote jobs, workers, standalone AFT, Windows, terminal calls (`pty`) or commands with a secret placeholder. At Open (`off`), this mechanism applies only to [`sudo`](module/aft.md#when-a-command-starts-sudo).

The program and subcommand determine whether AFT asks. For example, `npm login` can ask but `npm test -- -t login` does not. A program with known login files can run inside when none exists. Sign-in calls and programs that use closed service sockets or might use a login that AFT can't see don't get that exception. A token supplied by the command can keep the call inside. If a variable points to a file or socket instead, AFT asks only when all the named places exist and are closed by the sandbox. An SSH address counts as closed. AFT does not drop a pointing variable to make the program use a default instead. For example, a `KUBECONFIG` that names an open file and a closed file stays as set, and the call stays inside.

Use [`sandbox.programs`](settings.md#sandboxprograms) in your user settings to change which programs can ask. A project can't change it. For example:

```jsonc
{
  "sandbox": {
    "programs": { "my-deploy": "ask", "vercel": "inside" }
  }
}
```

With `sandbox.escape: "ask"`, each start that needs approval asks unless a saved approval covers it. **Always allow in this project** saves a separate permission for the invoked name and pins the file AFT starts. This approval doesn't cover interpreters, modules, or what the program reads or runs from the project. It also doesn't cover `escape_sandbox` requests for whole commands, or the same launcher called by another name. AFT asks again after the program changes contents. With `sandbox.escape: "allow"`, a listed call that would ask normally runs outside without a card, including a publishing call. `sudo`, `su`, `doas` and `pkexec` don't use saved approvals or skip approval because of `allow`.

### Additional login and service restrictions

At every sandboxed level on macOS and Linux, AFT closes additional saved logins and service sockets for local main agents and workers that can use `escape_sandbox`. This includes eligible terminal and secret-placeholder commands, which can't ask at program start. The extra restrictions don't apply to other routes, remote runs, standalone AFT, or Windows. This doesn't remove existing restrictions, such as the deny for `/var/run/docker.sock` where it already applies. File tools refuse the additional login places even when the shell restrictions don't apply.

The service restrictions cover Docker, containerd, Podman, Colima, OrbStack, Lima, Rancher Desktop, Parallels and libvirt. They include a Unix socket named by `DOCKER_HOST` or `CONTAINER_HOST` at command start. AFT also closes VM keys in places such as `~/.lima/_config`, `~/.orbstack/ssh` and Colima's per-profile `ssh_config`. Login protections cover the operator's saved login paths, including known environment overrides. Examples are Helm's registry config and Vercel's `auth.json`. Disabling the question for a program doesn't open these places. See [the Linux backend limits](#linux-and-windows-guarantee-boundary).

### Standard deny list (macOS)

Read and write protection covers:

- `~/.ssh`, `~/.gnupg`, `~/Library/Keychains`, `~/.aws`, `~/.config/gcloud`, `~/.azure`, `~/.config/gh`, `~/.netrc`, `~/.git-credentials`, `~/.config/git/credentials`, `~/.docker/config.json`, `~/.npmrc`, `~/.pypirc`, `~/.kube/config` and `~/.cargo/credentials*` (including future filename suffixes).
- CortexKit data and state: `~/.local/share/cortexkit`, `~/.local/state/cortexkit`, their absolute XDG equivalents, AFT's resolved storage and the session store. This includes other agents' private stores. Daemon connection files selected through trusted configuration, `SUBC_CONNECTION_FILE`, `XDG_RUNTIME_DIR/subc-connection.json` and the production runtime path are protected even outside those trees. User `sandbox.read_deny` paths are protected as well. The settings folder (`~/.config/cortexkit` or `$XDG_CONFIG_HOME/cortexkit`) is not protected: commands can read it, and file tools follow `file_access.outside_project`. Secrets belong in the vault, not there.

Private-store read exceptions are the checkout pool (so sibling checkout reads work), the current checkout and task I/O/temp, placed CortexKit binaries (`~/.local/share/cortexkit/bin` and the XDG equivalent), and the exact shim executable, `<storage>/shims`, content-keyed Git hook directory, and Git-resolved metadata/hook paths. AFT storage defaults to `<XDG_DATA_HOME>/cortexkit/aft` or `~/.local/share/cortexkit/aft`; [storage overrides](#storage-root-environment-override) can relocate it. The session store is the task directory under `<storage>/bash-tasks/<session-hash>`. These exceptions do not expose other agents' stores. Sandboxed shells can also read the file-tool-readable saved command files in their own harness/session (including local captures of remote commands), never saved launch environments or other private storage; macOS matches only those filenames, while Linux strict snapshots existing files from the 500 most recently modified task entries at launch and leaves older or later-created files unreadable until a subsequent eligible snapshot, without adding write access beyond the current task's existing I/O grant.

Additional write denies cover:

- The Alfonso worktree pool, except the current checkout and the narrow shared Git object/ref/log/packed-ref grants needed for commits and branch deletion. Registered main and sibling worktrees outside those trees are also protected. This is a known-checkout boundary: a previously unknown, unrelated checkout outside these locations is not discovered by a filesystem-wide scan.
- CortexKit data/state and AFT storage, except the current checkout and the current task's AFT-owned I/O/temp/scratch. Managed shim and hook executables remain immutable.
- `~/.zshrc`, `~/.zprofile`, `~/.bashrc`, `~/.profile`, `~/.gitconfig`, `~/.config/git` and `~/Library/LaunchAgents`.
- The repository's Git `config`, linked `config.worktree`, default and effective hooks directories, core's hook stubs, and the resolved `mason.originalHooksPath` target. Git binding files and executable project policy (`.cortexkit/aft.jsonc`, `.cortexkit/aft/filters`) remain protected too.

- The folders in `sandbox.write_deny`, with the exceptions below.

Deny targets are re-canonicalized at launch, including missing/dangling targets; standard also retains alias paths and matches ASCII case aliases for protected names on case-insensitive volumes. Write protection includes replacing enclosing governance directories, not just overwriting their files.

### Protected folders

`sandbox.write_deny` lists folders that sandboxed commands may read but not change, for example `["~/code"]` to keep an agent in one project from changing the others. It is empty by default, and AFT protects no project folder of its own choice. Paths must be absolute or start with `~`. A project's settings can neither set nor shorten the list, and a list with more than 64 entries is refused. Changes apply to new commands.

The setting counts at `credentials` and `standard`. `strict` ignores it, because commands there can write only to listed folders anyway. The most specific folder decides:

- Inside a protected folder, these stay writable: the project with the Git data its commits need, folders you approved, AFT's task folders, a worker's configured build target, and `sandbox.write_allow` folders.
- A protected folder inside a writable one is protected.
- When `write_deny` names the project itself or a folder you approved, that folder stays writable. When it names the same folder as `write_allow`, the folder is protected.

For a symbolic link, both the link and the folder it points to are protected. On Linux, the protection needs bubblewrap, a folder that doesn't exist is protected only once it exists, and a link inside the project stops the command with a message. File tools don't use this list; `file_access.outside_project` governs them.

### Worker project execution controls

In `standard` and `strict`, worker shells add editor, agent and shell-tooling controls to the checkout write denies. The paths are relative to each writable project, worktree or granted checkout root. They include `.mcp.json`, `.vscode/`, `.idea/`, `.claude/commands/`, `.claude/agents/`, `.claude/settings.json`, `.claude/settings.local.json`, `.cursor/`, `.zed/`, `.opencode/`, `opencode.json`, `opencode.jsonc`, `.pi/`, `.codex/` and `.github/copilot-instructions.md`. Startup and tooling controls include `.bashrc`, `.bash_profile`, `.profile`, `.zshrc`, `.zshenv`, `.zprofile`, `.envrc`, `.gitconfig`, `.gitmodules` and `.ripgreprc`.

On macOS these pathname denies also cover direct creation of missing controls and ASCII case variants. They do not affect shells run by the coordinating agent (the head), or any shell at the `off` or `credentials` level.

### Linux and Windows guarantee boundary

**Linux with bubblewrap:** Local launches use `/usr/bin/bwrap` when its user-namespace probe succeeds. `credentials` masks the credential floor and configured `sandbox.read_deny` paths, mounts `sandbox.write_deny` folders read-only, but otherwise leaves filesystem access broad. `standard` also masks private stores, with explicit checkout and task exceptions, and uses read-only mounts for protected checkout controls and sibling trees. The mount layer can hide protected socket paths and protect existing nested paths that Landlock cannot subtract from a writable root. An absent mount target can be reported as unenforced; for example, an existing common Git `info/` directory can be mounted read-only before `info/attributes` exists, but an absent `info/` directory cannot be bound. The same applies to the worker project controls: a worker can still create an absent `.mcp.json` or a missing `.vscode/` tree inside a writable checkout, but an existing `.vscode/` can be mounted read-only even before `tasks.json` exists. These profiles do not isolate general network access or all Unix sockets. `strict` combines its Landlock allowlist with the mount layer on these local launches.

**Linux direct Landlock:** AFT falls back when `/usr/bin/bwrap` is missing or its probe reports that unprivileged user namespaces are unavailable. Other probe or sandbox setup errors refuse the launch rather than silently dropping the mount layer. Once bubblewrap has worked in a running AFT, there is no fallback any more: while bubblewrap fails, commands are refused. `credentials` and `standard` split their broad read grants around the built-in and configured read denies. Without bubblewrap neither profile is a filesystem write boundary. AFT does not install bubblewrap automatically; `ck doctor` says when it is missing, too old or not allowed to work, and how to change that. `aft sandbox-launch --support` prints the backend that launches use.

- A new entry in a folder whose read grant was split stays unreadable to the running command until the next command recomputes the grants.
- A command can still list names in a denied folder, even when it cannot read the contents of the files inside it.
- On Linux without bubblewrap, the launcher normally makes a command's local connections itself, and only to sockets in the project's folder, in the task's temporary folder, and to AFT's own. AFT can't filter these connections in a container that blocks `pidfd_getfd`. At `credentials` and `standard`, a command can still reach a socket hard-linked into the project. If `kernel.yama.ptrace_scope` is 2 or 3, no local connection works through the launcher.
- The launch report (`sandbox-launch: profile=… backend=… unenforced=[...]`) lists only restrictions that are not enforced. It goes to AFT's log, once for each different text, and never into the command's output, unless the launch is refused. If AFT cannot list a folder at launch, `credentials` and `standard` leave reads allowed there and report the denies below it as unenforced.

Linux `strict` retains the allowlist and requires Landlock (Linux 5.13 or newer). On Landlock ABI 1 and 2 (before Linux 6.2) a system call filter refuses what those versions can't stop, truncating a file by name; `truncate(2)`, `openat2` and `io_uring` are then unavailable to the command, and on ABI 1 a move between two folders answers `EXDEV`. Invalid profiles, unavailable kernels and writable grants that overlap mandatory credential/private-store denies fail closed with `sandbox_unavailable`: Landlock cannot subtract those secrets from a writable parent. Its direct-Landlock guarantee applies to canonical paths without pre-existing aliases into a granted tree:

- Nested write denies inside writable roots cannot protect `.git/hooks`, `config.worktree`, `.cortexkit` or the worker project execution controls; each limitation is reported. A worker can create or modify any of those project controls inside its writable checkout with direct Landlock. `REFER` is granted only with writable roots to prevent newly created hard links from widening access. Pre-existing hard links, bind mounts, case-insensitive/overlay aliases and pre-opened descriptors remain outside this guarantee.
- Landlock itself does not filter Unix-domain socket connections; the launcher handles those connections as described above. TCP/DNS remain open; strict's default/operator-selected sccache loopback ports are reported as unenforced because blocking only those destinations would require restricting all other ports too.
- Project reads may be split around nested denies using children present at launch. Newly created root-level files may remain unreadable until the next command recomputes grants. Shared `/tmp` and sensitive runtime trees are not granted by strict.
- `/proc` is readable for tooling. With Yama `ptrace_scope=0`, another same-UID process can expose environment or memory; missing/unreadable Yama configuration produces a conservative exposure warning.
- In Linux strict, Cargo credential files found by the launch-time scan and their resolved symlink targets receive denies. Landlock cannot express credential filename-prefix denies, so future matching filenames are reported as `credential_filename_prefix_future_entries_unenforced_on_landlock` rather than claimed protected by a prefix rule.

On Windows, sandboxed commands can reach the internet and localhost, but not other computers on the local network.

On Windows, sandboxed commands can write only to the project, approved folders, temp and tool caches. At `credentials` and `standard`, a `sandbox.write_deny` folder inside one of these is read-only.

### Retired sandbox settings

AFT replaces `"relaxed"` with `"standard"` in `sandbox.profile.worker` or `sandbox.profile.head`. It rewrites the user file once, with a notice and a backup of the original. It translates project files in memory with a notice and leaves them untouched. The translated value follows the same raise-only rule: a project worker at `relaxed` raises a user worker at `off` to `standard`. Run `npx @cortexkit/aft doctor --fix` to rewrite retired values explicitly.

`sandbox.enabled` is also retired. AFT rewrites it in the user file on load, with a backup, but does not automatically rewrite shared project config. From v0.64, a user file that still contains the key after an attempted rewrite is refused with `removed_config_key:sandbox.enabled; run npx @cortexkit/aft doctor --fix`. `doctor --fix` rewrites it as below while preserving JSONC comments and unrelated keys.

- `true` becomes `{ "worker": "strict", "head": "strict" }`.
- Explicit `false` becomes `{ "worker": "standard", "head": "off" }`.
- An absent `sandbox.enabled` key contributes no values and does not itself trigger a rewrite. Other retired settings are still migrated.
- Explicit `sandbox.profile` role values take precedence over the legacy boolean.

Heads previously ran without an OS sandbox unless `sandbox.enabled: true` was set. The translation preserves confinement for explicit `true`. The old boolean never controlled the forced stamped-worker jail; translating explicit `false` does **not** pin workers to strict.

## Config schema migration

### One index store per repository (v0.64)

v0.64 keeps one index store per repository, shared by all its checkouts, and
retires the settings that chose between the old index routes:

| Key | What happens |
| --- | --- |
| `views.idle_checkout_hours` | Renamed to `idle.checkout_hours` (same default, 168, and range, 1..=8760). Translated like the retired keys below: the user file is rewritten on load, a project file gets a notice. |
| `views.enabled` | Removed: AFT always uses the one store. |
| `views.callgraph_copies` | Removed: no checkout borrows another checkout's call graph. |
| `worktree.ram_overlay` | Removed: every worktree has its own index state, so there is no borrowed index to patch in memory. |

From v0.65.0, `views.enabled`, `views.callgraph_copies` and
`worktree.ram_overlay` are refused in user config with
`removed_config_key:<key>; run npx @cortexkit/aft doctor --fix`.
Project config still loads: AFT ignores these keys and shows the existing
notice explaining why each no longer does anything, without editing the file.
`npx @cortexkit/aft doctor --fix` removes them from either file.
`views.idle_checkout_hours` keeps its existing translation and release-gated
refusal policy; use `idle.checkout_hours` instead.

`indexes.trigram`, `indexes.semantic` and `indexes.callgraph` stay. With
`indexes.trigram: false` no text index is built, and grep and glob walk the
folder. `semantic.max_files` stays as a limit on embedding cost.

### Feature-based configuration (v0.58)

v0.58 replaces surface levels with one rule — a tool is registered unless it is
in `disabled_tools` — and makes the background indexes first-class
(`indexes.trigram`, `indexes.semantic`, `indexes.callgraph`, all default on).
From v0.64 AFT no longer reads the retired keys in the table below except
`bridge.hang_threshold`: they were retired in v0.62 or earlier, and a config
file that still sets one, in its base or in a `harnesses` block, is refused with
`removed_config_key:<key>; run npx @cortexkit/aft doctor --fix` (for an
`aft_`-prefixed name in `disabled_tools`, `<key>` is that name, for example
`aft_read`). `npx @cortexkit/aft doctor --fix` rewrites each one to its
current equivalent:

- **User file** (`~/.config/cortexkit/aft.jsonc`): AFT rewrites the file to the
  current keys the first time it reads it, with the same comment-preserving
  migration `npx @cortexkit/aft doctor --fix` performs. The previous text is
  kept beside it as `aft.jsonc.bak-<unix seconds>`, and one notice says the
  file was updated. A read-only file, or one AFT cannot write, is left alone
  and refused. While settings approval is on in CortexKit, AFT leaves the file
  alone and reads old names as the current ones.
- **Project file** (`<project>/.cortexkit/aft.jsonc`, including its
  `harnesses` blocks): it is shared through the repository, so AFT never
  writes it, and it is refused until you run `npx @cortexkit/aft doctor --fix`
  in the project.

`bridge.hang_threshold`, retired in v0.63, is still read: AFT drops it with a
notice, and `doctor --fix` deletes it.

| Retired input | What `doctor --fix` writes |
| --- | --- |
| `tool_surface`, `hoist_builtin_tools`, `enabled` | `disabled_tools` |
| `search_index`, `experimental_search_index` | `indexes.trigram` |
| `semantic_search`, `experimental_semantic_search` | `indexes.semantic` |
| `callgraph_store` | `indexes.callgraph` |
| `github.enabled` | `github.read`, `github.write`, `github.shim` |
| `gh_read.enabled`, `gh_shim.enabled` | `github.read`, `github.shim` (`gh_shim.binary_path` stays) |
| `idle.lsp_ttl_minutes` | `lsp.idle_minutes` |
| `inspect.tier2_soft_deadline_ms`, `inspect.max_drill_down_items` | removed (they had no effect) |
| `bridge.hang_threshold` | removed (no effect: see [Bridge request timeouts](#bridge-request-timeouts)) |
| `inspect.tier2_idle_minutes` | removed (no effect: whole-repository analyses run only when `aft_inspect` is called) |
| `aft_read`, `aft_write`, `aft_edit`, `aft_apply_patch`, `aft_grep`, `aft_glob`, `aft_bash` in `disabled_tools` | `read`, `write`, `edit`, `apply_patch`, `grep`, `glob`, `bash` |

Rewrite rules: an explicit `tool_surface` in the user base is a complete
registration choice (`"all"` → `[]`, `"recommended"` → `["aft_callgraph",
"aft_delete", "aft_move"]`, `"minimal"` → everything except `aft_outline`,
`aft_zoom` and `aft_safety`); without one, the default `["aft_move",
"aft_delete"]` is united with names generated by other legacy gates.
`hoist_builtin_tools: false` generates the seven host names; top-level
`enabled: false` generates every tool. It no longer turns AFT off: the
trigram, semantic and callgraph indexes still build, and the migration notice
says so. To keep AFT from indexing a repository, also set `indexes.trigram`,
`indexes.semantic` and `indexes.callgraph` to `false`. False `backup.enabled`,
`inspect.enabled` and `bash`/`bash.enabled` only switch their behaviour off;
they no longer remove tool registrations (a load with one and no
`disabled_tools` warns `legacy_runtime_gate_runtime_only`), so list the tools
in `disabled_tools` to unregister them. An explicit `disabled_tools` in the same
block, including `[]`, wins over every generated name. Project configs cannot
disable `aft_safety` or host tool slots, whether directly or through a legacy
key.

A configuration AFT cannot use — a file that does not parse or a missing
`subc.connection_file` — no longer falls back to defaults. The plugin still loads, every AFT tool call
returns the error and how to fix it, the sidebar and status show it, and no
indexing starts until the file is fixed and the host restarted.

When `subc.connection_file` points to a running CortexKit service with AFT 1.0 or later, the OpenCode and Pi plugins use their own AFT program for the project instead, just as if the setting were absent. They show a notice once and keep using their own program until restarted. An unreachable or broken service still reports an error; it does not switch the plugins to their own program.

When `FASTEMBED_CACHE_DIR` is not set, the local embedding model is cached in
`$XDG_CACHE_HOME/fastembed` if `XDG_CACHE_HOME` is an absolute path, otherwise
`~/.cache/fastembed`.

### Earlier migrations

v0.18 reorganized experimental flags. Old config files using the flat shape:

```jsonc
{
  "experimental_search_index": true,
  "experimental_semantic_search": true,
  "experimental_lsp_ty": true,
  "experimental_bash_rewrite": true,
  "experimental_bash_compress": true,
  "experimental_bash_background": true
}
```

had their `experimental_lsp_ty` and `experimental_bash_*` keys migrated
automatically on first load to the v0.18 shape (the two index keys are now
translated as described above instead of being rewritten):

```jsonc
{
  "experimental": {
    "lsp_ty": true,
    "bash": { "rewrite": true, "compress": true, "background": true }
  }
}
```

The original file is rewritten in place (both `.jsonc` and `.json` candidates are migrated).
JSONC comments are preserved. Both user-level and project-level configs are migrated
independently. The migration is idempotent — running again is a no-op.

**v0.27.2** further graduated the bash flags out of `experimental`. The canonical shape is the
top-level `bash` block shown above, and `experimental` now holds only `lsp_ty`.

From v0.64 a config that still sets one of the flat `experimental_*` keys or an
`experimental.bash` block is refused like the keys in
[Feature-based configuration](#feature-based-configuration-v058).
`npx @cortexkit/aft doctor --fix` moves them to `experimental.lsp_ty`,
`indexes` and top-level `bash`. A block that sets any of `rewrite`, `compress`
or `background` becomes a `bash` block with the flags it left out set to
`false`, as the old block treated them; a block with only the
`long_running_reminder_*` settings moves them to `bash` and leaves the flags at
their defaults.

## Language servers (LSP)

`lsp.max_servers` limits live language-server clients plus starts in progress
across the AFT process. The default is `8`; use a nonnegative integer (`0`
prevents new starts). Before refusing a start, AFT detaches and stops the least
recently used client that is not starting and has no pending requests. If all
slots are busy, diagnostics inspection is **PARTIAL**, with `failed_producer`
and `uncovered_file` gaps naming the server that could not run and the files
left unchecked. A later request retries rather than caching the capacity
failure. Project config may lower, but never raise, the user's value
(or the default when unset). A project's lower value limits that root's share,
not the process budget available to other roots. The limit applies to all
language-server kinds.

`lsp.worker_rust_analyzers` limits rust-analyzer processes for worker sessions,
including starts in progress. The default is `2`; use a nonnegative integer.
Project config may lower the limit for its own root, but cannot raise the user
limit or reduce the budget available to other roots. This setting applies live
to new starts and does not stop already running analyzers. A value of `0`
prevents new worker rust-analyzer starts; inspect reports **PARTIAL** with
`rust_analyzer_capacity_exhausted` when it cannot start one. Head analyzers do
not count toward this limit. The general `lsp.max_servers` limit still applies.

Under the daemon, one AFT process serves every harness's sessions, so both
limits are budgets shared by all of them and come from the top-level user
value. A value in a `harnesses.<name>` block, like a project value, can lower
the limit for that harness's roots but never raises the shared budget. In
standalone mode each AFT process serves one harness, so that harness's value
sets the process budget.

TypeScript packages in one repository share a server per resolved SDK version,
even with separate `node_modules` installs and no root `package.json`. Packages
pinned to different SDKs keep separate servers and diagnostics at the same
repository root. Native TypeScript servers follow the same rule. An unreadable
version falls back to the canonical executable path instead of merging unknown
SDKs. Each opened file still uses its nearest TypeScript project configuration.

`lsp.idle_minutes` is **minutes since the last AFT tool call on that repository**,
not time since the language server last emitted a diagnostic. It defaults to
`60`; integer values are clamped to `5..=1440`. Set `lsp.idle_shutdown` to `false`
to disable idle reaping; it defaults to `true`. This does not prevent shutdown on unbind, eviction or daemon
shutdown, and is independent of `idle.root_ttl_minutes`. Reaped servers respawn
when next needed. The same activity definition applies to standalone and subc.

These are **tighten-only resource settings**: project config may lower the user's
number or turn idle shutdown on, but may not raise the number or turn idle shutdown off.
The Rust resolver reports attempts to loosen these limits. Both plugins apply the same floor. The default `60` is the floor
when the user did not set it. Active harness overrides obey their tier's trust
rules. Changes apply live, at the next request/maintenance boundary, without
restarting AFT. A project edit cannot remove an already published tightening
until reconnect; trusted user edits may change the user budget in either direction.

`inspect.categories` has exactly seven boolean keys: `diagnostics`, `todos`,
`dead_code`, `unused_exports`, `duplicates`, `cycles`, `complexity`. All default
to `true`. A false category is not scanned, built or refreshed, for scoped or
unscoped inspections; it emits only e.g. `dead code: off (inspect.categories.dead_code)`.
It cannot make the header PARTIAL and does not show a cached findings count.
Status bars use **`○` for off** (e.g. `T○`), distinct from `?` for unknown and
`0` for verified clean. Metrics remains internal and always computed for scoped
file counts; it is not a configurable or rendered category. Project config can
turn categories off, but cannot turn on a category the user turned off. Category
changes apply live; work already admitted retains its pinned configuration.
`inspect.enabled: false` remains the whole-tool runtime switch.

`idle.lsp_ttl_minutes` is replaced by `lsp.idle_minutes`.
`inspect.tier2_soft_deadline_ms` and `inspect.max_drill_down_items` were inert and
are removed (`inspect.tier2_pass_timeout_ms` and `aft_inspect.topK` are what they
used to approximate). These old keys are refused like the ones in
[Feature-based configuration](#feature-based-configuration-v058), including inside
harness blocks. `npx @cortexkit/aft doctor --fix`, and the automatic rewrite of
the user file, move the old idle value to `lsp.idle_minutes`, clamped to the new
range (an existing canonical value wins), and drop the two inert inspect keys.

AFT runs language servers in-process for post-edit diagnostics and for
`aft_inspect`. Servers are spawned lazily — only when a file matching their extensions is touched, and
only if their binary can be resolved from project `node_modules/.bin`, AFT's managed cache, or
`PATH`. Python-family servers additionally check the selected nested workspace's `.venv` or
`venv` first.

AFT sets `GIT_OPTIONAL_LOCKS=0` for every language server so Git status calls by server descendants skip optional index locks; mandatory Git write locks are unaffected.

**Built-in servers** (auto-registered, no config needed). `lsp.disabled` and `lsp.servers`
use the ids:

| Id | Server | Languages | Binary |
|---|---|---|---|
| `typescript` | TypeScript Language Server | `.ts .tsx .js .jsx .mjs .cjs .mts .cts` | `typescript-language-server` |
| `typescript-native` | TypeScript 7 and later (see below) | the same as `typescript` | `tsc --lsp --stdio` |
| `python` | Pyright | `.py .pyi` | `pyright-langserver` |
| `rust` | rust-analyzer | `.rs` | `rust-analyzer` |
| `go` | gopls | `.go` | `gopls` |
| `bash` | bash-language-server | `.sh .bash .zsh` | `bash-language-server` |
| `yaml` | yaml-language-server | `.yaml .yml` | `yaml-language-server` |
| `ty` | ty (off by default, see below) | `.py .pyi` | `ty` |
| `clojure-lsp` | clojure-lsp | `.clj .cljs .cljc .edn` | `clojure-lsp` |
| `dart` | Dart Language Server | `.dart` | `dart` |
| `elixir-ls` | elixir-ls | `.ex .exs` | `elixir-ls` |
| `fsharp` | FSAutoComplete | `.fs .fsi .fsx .fsscript` | `fsautocomplete` |
| `gleam` | Gleam Language Server | `.gleam` | `gleam` |
| `haskell-language-server` | haskell-language-server | `.hs .lhs` | `haskell-language-server-wrapper` |
| `jdtls` | Eclipse JDT Language Server | `.java` | `jdtls` |
| `julials` | Julia Language Server | `.jl` | `julia` |
| `nixd` | nixd | `.nix` | `nixd` |
| `ocaml-lsp` | ocaml-lsp | `.ml .mli` | `ocamllsp` |
| `php-intelephense` | Intelephense | `.php` | `intelephense` |
| `ruby-lsp` | ruby-lsp | `.rb .rake .gemspec .ru` | `ruby-lsp` |
| `sourcekit-lsp` | SourceKit-LSP | `.swift` | `sourcekit-lsp` |
| `csharp` | Roslyn Language Server | `.cs .csx` | `roslyn-language-server` |
| `razor` | rzls | `.razor .cshtml` | `rzls` |
| `slang-server` | slang-server | `.sv .svh .v .vh` | `slang-server` |
| `clangd` | clangd | `.c .cpp .cc .cxx .c++ .h .hpp .hh .hxx .h++` | `clangd` |
| `lua-ls` | lua-language-server | `.lua` | `lua-language-server` |
| `zls` | zls | `.zig .zon` | `zls` |
| `tinymist` | tinymist | `.typ .typc` | `tinymist` |
| `kotlin-ls` | kotlin-language-server | `.kt .kts` | `kotlin-language-server` |
| `texlab` | texlab | `.tex .bib` | `texlab` |
| `oxlint` | oxlint | `.ts .tsx .js .jsx .mjs .cjs .mts .cts .vue .astro .svelte` | `oxlint` |
| `terraform` | terraform-ls | `.tf .tfvars` | `terraform-ls` |
| `vue` | Vue Language Server | `.vue` | `vue-language-server` |
| `astro` | Astro Language Server | `.astro` | `astro-ls` |
| `prisma` | Prisma Language Server | `.prisma` | `prisma` |
| `biome` | Biome | `.ts .tsx .js .jsx .mjs .cjs .mts .cts .json .jsonc` | `biome` |
| `svelte` | Svelte Language Server | `.svelte` | `svelteserver` |
| `dockerfile` | Dockerfile Language Server | `.dockerfile` | `docker-language-server start --stdio` (preferred); `docker-langserver --stdio` fallback |

Docker's `docker-language-server` is preferred when available and runs with `start --stdio`.
The npm `docker-langserver` server remains a fallback; AFT can auto-install
`dockerfile-language-server-nodejs` when `lsp.auto_install` is enabled.

**TypeScript 7 and later** ship no `tsserver.js`, so `typescript-language-server` cannot
serve them. When the nearest installed `node_modules/typescript/package.json` reports version
7 or later, AFT starts the compiler's own language server instead: the platform package's
`@typescript/typescript-<os>-<cpu>/lib/tsc --lsp --stdio`, run directly rather than through the
Node wrapper in `node_modules/.bin`. Its id is `typescript-native`. Each TypeScript 7
installation gets its own server, separate from `typescript-language-server`, so a monorepo that
mixes TypeScript 5 and 7 packages runs
both. The choice follows what is installed, never the lockfile. `lsp.disabled: ["typescript"]`
turns both off; `typescript-native` turns off only the native server. If the platform package is
missing, or the installed version is unreadable, AFT reports a named gap and starts nothing.
The built-in `typescript-language-server` is only swapped when you have not pointed the
`typescript` server at another binary.

**Experimental:** `ty` (Astral's Python type checker) — gated behind
`experimental.lsp_ty: true` or `lsp.python: "ty"`. When enabled, ty runs alongside Pyright
unless you also disable Pyright via `lsp.disabled: ["python"]` (or use `lsp.python: "ty"`
which does both automatically). Python-family servers first look for their binary in the selected
nested workspace's `.venv` or `venv`, then its `node_modules/.bin`, the configured project root's
`node_modules/.bin`, AFT's managed cache, and `PATH`. While ty remains alpha,
`lsp.python: "auto"` stays on Pyright rather than silently changing diagnostic semantics based on
which binaries happen to be installed.
For Pyright, AFT also returns the selected virtualenv interpreter through Pyright's
`workspace/configuration` request so imports resolve against that environment.

**Whose rights a server has:** a server runs code from the project, so it gets the rights of the
session that caused its start.

- For your own agent sessions, project-local server binaries and the interpreter selected for
  Pyright run with your rights. Enable language servers only for projects and virtual environments
  you trust.
- For a worker, a server on macOS and Linux runs inside the worker's
  [command sandbox](#native-command-sandbox), at the level of the worker's shell. If it can't start
  there, `inspect` names it as a gap. At the level `off` it runs with your rights.
- On Windows, a worker's server runs outside the sandbox. AFT then doesn't start a program that lies
  inside the worker's checkout. A server can still load plugins from the project by itself on
  Windows, and these run with your rights.
- Connected apps and other computers never start a server. `inspect` gives them the results that are
  already there, and names the rest as a gap.

**Registering a custom server:** add it under `lsp.servers` in your config. The example
configuration above shows registering `tinymist` for Typst files. Required fields per server:
`extensions` (array, leading `.` is stripped), `binary` (PATH lookup name). Optional:
`args`, `root_markers` (defaults to `[".git"]`), `disabled`.

**Disabling a built-in:** add the server's id to `lsp.disabled`. The table of
built-in servers above lists the ids. Custom servers use the key you registered them under in
`lsp.servers`. IDs are case-insensitive.

**Custom server fields:**

| Field | Required | Description |
|---|---|---|
| `extensions` | yes | Array of file extensions (leading `.` is stripped) |
| `binary` | yes | Binary name resolved against `PATH` |
| `args` | no | Args passed to the server (default: `[]`) |
| `root_markers` | no | Filenames whose presence anchors the workspace root (default: `[".git"]`) |
| `env` | no | Extra environment variables for the spawned process |
| `initialization_options` | no | JSON text passed to the server's LSP `initialize` request. Objects merge over built-in options; arrays and scalars replace them. Invalid JSON prevents only that server from starting. |
| `disabled` | no | Skip this server even though it's registered |

Rust-analyzer's automatic diagnostic checks (flycheck) no longer run `cargo check`
on save or workspace reload by default.
Its in-memory analysis remains enabled; `aft_inspect` runs an explicit compiler
check when needed and reuses a saved result while the checkout inputs are unchanged.
To restore automatic checks, set the following in your **user** config:

```jsonc
{ "lsp": { "servers": { "rust": {
  "initialization_options": "{\"checkOnSave\":true}"
} } } }
```

This keeps the built-in Cargo `--locked` arguments. To override those arguments,
set `cargo.extraArgs` or `cargo.metadataExtraArgs` explicitly, for example to `[]`.

**Missing-tool warnings:** on startup, AFT detects configured-but-missing formatters, type
checkers, and LSP binaries (for languages your project actually uses) and surfaces a one-time
notification per warning through whatever notification channel the harness exposes (OpenCode's
ignored-message channel, Pi's status messages). Dismissed warnings do not re-fire on plugin
updates — dedupe is per-warning-content, persisted in `<storage_dir>/warned_tools.json`.

## LSP auto-install

AFT auto-installs language servers your project actually needs. npm-distributed servers are
installed with `npm install --no-save --ignore-scripts` into AFT's cache (works under Node-only
hosts, no Bun required); standalone binaries (clangd, lua-ls, zls, tinymist, texlab) download from
GitHub releases. If one of these standalone servers is already on your PATH, AFT uses yours and
downloads nothing, unless you pin a version of it in `lsp.versions`. The cache lives at `~/.cache/aft/lsp-packages/` and `~/.cache/aft/lsp-binaries/`
(Windows: `%LOCALAPPDATA%/aft/...`).

AFT writes failed or skipped language-server installs to its log, with the server, project root,
and reason. It doesn't send an install summary to the session. Configure can still warn that a
server binary is missing.

Configure via `lsp.*`:

```jsonc
"lsp": {
  // Auto-install relevant language servers when AFT configures a project. Default: true.
  // Set false to require manual install (servers still work if on PATH).
  "auto_install": true,

  // Supply-chain grace window in days. AFT only installs versions that have
  // been on the registry / GitHub releases for at least this many days,
  // defending against newly-published malicious versions that get yanked
  // within hours of detection. Default: 7. User pins via `lsp.versions`
  // bypass this.
  "grace_days": 7,

  // Per-package version pin map. Pins bypass the grace filter.
  // Keys: npm package name OR `owner/repo` for GitHub-hosted servers.
  "versions": {
    "typescript-language-server": "5.0.0",
    "clangd/clangd": "21.1.0"
  }
}
```

**Trust boundary:** `lsp.auto_install`, `lsp.grace_days`, `lsp.versions`, `lsp.servers`, and
`lsp.disabled` are **user-only** — values from project config (`<project>/.cortexkit/aft.jsonc`)
are stripped on load. A hostile repository cannot weaken your supply-chain
defenses, redirect AFT to download a different binary, or silently disable LSPs you rely on.
The plugin logs a warning when it strips a project-level setting.

**Trust-On-First-Use (TOFU) verification:** AFT records the SHA-256 of every downloaded
GitHub release archive in `.aft-installed`. If the same tag is ever re-installed with a
different hash, AFT refuses the install and points to `aft doctor --clear` for manual
recovery. The hash is also logged to the plugin log on every install for forensic comparison
against published checksums.

**What we do not do (yet):** AFT does **not** ship a vetted checksum allowlist. The TOFU
defense above only protects against post-cache-warmup tampering; the very first install of
any tag is accepted as-is once it passes the grace window and TLS verification. Supply-chain
attacks faster than the grace window are a residual risk. A fully-vetted allowlist is on the
roadmap.

## Bridge request timeouts

`bridge.request_timeout_ms` (user config only, default 30000) is the transport
budget for one request to the shared `aft` process. A request that runs out of
it fails on its own, with a note that a timed-out edit may still have been
applied; other requests and the shared process are not affected. Timeouts never
restart the shared process. Its hang watchdog restarts it when a request sent
since the process last wrote a message has gone unanswered, with no message of
any kind from the process, for twice the longest budget among those requests and the calls still
waiting (at least 60 seconds). This happens even if every caller has already
timed out, so the next call gets a fresh process. A call to a read-only
tool (`read`, `outline`, `zoom`, `grep`, `glob`, `search`, `callgraph`,
`inspect`) cut off by that restart is retried once, unless it was cancelled.

`bridge.hang_threshold` used to count timeouts toward that restart and no longer
does anything. It is retired: loading drops it with a one-line notice, the
user file is rewritten automatically, and `npx @cortexkit/aft doctor --fix`
removes it from a project file.

## Durable logs and performance ticks

AFT keeps its own logs under `<storage_root>/logs/`. The storage root follows the
same resolution as indexes and other persistent data: `AFT_STORAGE_DIR`, then
`XDG_DATA_HOME/cortexkit/aft` when set, then the platform data directory (normally
`~/.local/share/cortexkit/aft` on Linux and macOS, or `%LOCALAPPDATA%/cortexkit/aft`
on Windows). See [Uninstall paths](#uninstall-paths) for the complete fallback order.

- Rust module processes write `aft-<pid>.log`. Each process file rolls at 32 MiB
  into one `.1` backup; files from dead PIDs are removed after 24 hours, and the
  log folder is kept under 200 MiB. Module records use the CortexKit log format,
  for example `2026-12-26T17:35:00.000Z WARN  aft.lsp: server exited`. When the
  harness is known, the record can bind a session after the logger name, such
  as `[session=opencode:ses_abc]`.
- OpenCode and Pi plugin messages share `aft-plugin.log`, which also rolls at
  32 MiB into one `.1` backup. The `[aft-plugin]` and `[aft-pi]` tags identify
  the source.
- Module lines continue to go to stderr as well, so daemon capture remains
  available while the durable files provide a module-owned history. The plugins
  do not copy these records into `aft-plugin.log`.

When AFT is active, the module emits a `perf tick:` line at most once per minute.
It summarizes watcher and drain activity, Tier-2 and semantic work, callgraph
invalidations, executor completions, and oldest queued-job ages since the prior
tick. Idle intervals stay silent. `RUST_LOG` keeps its existing env_logger
semantics and defaults to `info`.

## Working with large repositories

If you point AFT at a very large directory (monorepo root, `~/Work`, `/home`, etc.), certain
features guard against unbounded work to keep the bridge responsive:

- **Call-graph ops** (`callers`, `trace_to`, `trace_data`, `impact`) use the persisted store and
  are not capped by the removed legacy in-memory reverse-index limit.
- **Semantic indexing** embeds at most `semantic.max_files` source files (default 20,000), a
  limit on embedding cost and time; files past it are not embedded. Raise it
  when using a remote backend that embeds server-side, or lower it on memory-constrained machines.
- **`grep`, `glob`, `read`, `edit`, and other tools** work at any size.

Commands with heavier workloads get longer per-call timeouts: 60s for `callers`, `trace_to`,
`trace_data`, `impact`, `grep`, `glob`; 45s for `semantic_search`; 30s for everything else.
For best results in very large trees, point AFT at a specific project subdirectory.


## Ignoring files (`.gitignore` / `.aftignore`)

Every AFT walk — trigram index, semantic index, call graph, and `aft_inspect` —
honors `.gitignore` (including `.git/info/exclude` and nested `.gitignore`
files) and skips common build directories (`node_modules`, `target`, `dist`,
`build`, `.venv`, and similar). In a folder that is not a git repository, AFT
still applies `.gitignore` files and your global git excludes file
(`core.excludesFile`); `.git/info/exclude` only exists inside a repository.

AFT also honors an optional **`.aftignore`** file: the same syntax as
`.gitignore`, hierarchical, and working in non-git projects, layered on top of
`.gitignore`. Use it to exclude paths AFT shouldn't index that you can't put in
`.gitignore` — most commonly git submodules. Edits under an `.aftignore`d path
also stop triggering reindexing.

Naming a file explicitly in `grep` (e.g. `path: "captures/log.txt"`) searches it
even when it is gitignored or `.aftignore`d, matching ripgrep — an explicitly
named file is always searched.

## Oxlint language server

Install Oxlint in the project with `npm install --save-dev oxlint` and add an
`.oxlintrc.json` or `.oxlintrc` configuration file to enable its JS/TS diagnostics.
AFT starts `node_modules/.bin/oxlint --lsp` (supported since Oxlint 1.29.0).
If the project's `node_modules/.bin/oxc_language_server` is present, AFT prefers
that standalone server with no arguments, including when both binaries exist.
This supports older releases that lack `--lsp` without probing the version on
every start. AFT does not auto-install Oxlint; the project's dependency controls
its version. Current releases such as 1.86.0 use `oxlint --lsp` only.
