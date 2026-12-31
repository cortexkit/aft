# CLI commands

AFT 1.0 needs CortexKit service 0.25.68 or newer.

| Command | What it does |
|---|---|
| `ck setup --with aft` | Set up CortexKit with AFT. |
| `ck health aft` | Check whether AFT is ready. |
| `ck module logs aft` | Show AFT's log. |
| `ck module restart aft` | Restart the AFT module. |
| `ck doctor` | Check AFT and the rest of CortexKit. |
| `ck doctor --issue` | Prepare a report for a problem. Review it before sending it. |

## The installed program

CortexKit installs AFT as `ck-aft`. Use the full path; the install folder isn't
on your `PATH`. Don't substitute `aft`: it may be an older version on the same computer.

- **macOS and Linux:** `~/.local/share/cortexkit/bin/ck-aft`. On a Mac, this is a link to the program in its app bundle.
- **Windows:** `%LOCALAPPDATA%\cortexkit\bin\ck-aft.exe`.

For example, show the version on macOS or Linux:

```sh
~/.local/share/cortexkit/bin/ck-aft --version
```

On Windows, in PowerShell:

```powershell
& "$env:LOCALAPPDATA\cortexkit\bin\ck-aft.exe" --version
```

Use the same path with `--help` to list commands, or add `--help` to a command
to see its options. Agents call AFT's tools through the service, not this command line.

| Arguments to the installed program | What they do |
|---|---|
| `index` | Build a one-shot snapshot for the folders listed in `index.roots`. |
| `profile --seconds 4` | Sample CPU use in a running AFT module. Use `--memory` or `--writes` for memory or disk writes instead. Use `--pid` to select a process. |
| `cache clean-old` | Preview or remove old indexes after moving the cache to a separate volume. Stop the CortexKit service first. See [Rebuildable cache root](config.md#rebuildable-cache-root-storagecache_dir). |
| `cache clean-local-model` | Preview or remove unused FastEmbed files. |
| `backups purge` | Preview or remove undo history early. |

## Remove an unused local search model

After switching away from FastEmbed, pass `cache clean-local-model` to the installed
program to see what can be removed. Add `--yes` to remove it and `--json` for a report with `would_remove`
(dry run) or `removed`, `kept`, and `freed_bytes`.
The command leaves everything alone if settings still select FastEmbed or cannot be read.
It looks for the model and vectors in the storage folder and any separate `storage.cache_dir`.
A disconnected cache folder is reported as kept. The command leaves system-installed runtimes alone.
It exits with 1 if it cannot remove something, or 2 for invalid arguments. Retry if the index was busy.

## Remove undo backups early

Backups normally go away only when a file passes its undo history limit or a session has
been idle for 72 hours. A long-running session keeps its backups, including copies from a large delete.

```sh
~/.local/share/cortexkit/bin/ck-aft backups purge --path ~/projects/example
```

- `--path` selects every backup recorded for that file, or for anything under that directory,
  in every session and harness. Paths are resolved the way AFT records them (absolute,
  symlinks in parent directories resolved) and compared by whole path components, so
  `--path /a/b` never matches `/a/bc`.
- `--session` selects every backup of one session. With `--path` too, only that session's
  backups under the path are selected.
- `--harness` narrows to one harness storage namespace (`opencode`, `pi`, `runner`, or an
  `mcp--…`/`fed--…` directory name). The default is all of them.
- At least one of `--path` or `--session` is required.
- Without `--yes` the command is a dry run: it prints what it examined and what it would
  remove (backup stacks, entries, files, bytes, database rows, the sessions affected, and a
  few sample paths) and removes nothing. With `--yes` (or `-y`) it also prints what it removed.
- `--json` prints the report as JSON, or a JSON error if no report is available.

The command exits non-zero when any selected backup could not be fully removed and lists
each one, saying whether undo can still see it or only leftover files remain.

When an AFT daemon is running it holds backup history in memory, so the command sends the
purge to the daemon, which clears its memory, the backup files and the database rows
together. With no daemon the command performs the purge itself using the same locks. If a
daemon is running but the purge through it fails, the command stops rather than purging
behind its back. Afterwards, undo for a purged file reports that there is no undo history.

```
$ ~/.local/share/cortexkit/bin/ck-aft backups purge --path ~/projects/engram/keystore
aft backups purge: dry run, nothing removed (rerun with --yes to remove)
ran by: daemon
storage: /Users/me/.local/share/cortexkit/aft
filter: path=/Users/me/projects/engram/keystore session=any harness=any
examined: 2 namespace(s) [opencode, pi], 9 session dir(s), 12410 disk stack(s), 12410 database stack(s), 12130 cached stack(s), 0 skipped
matched: 12124 stack(s), 12124 entries, 24248 file(s), 3214567890 byte(s), 12124 database row(s), 1 session(s) [ses_abc]
sample paths:
  /Users/me/projects/engram/keystore/a.key
```
