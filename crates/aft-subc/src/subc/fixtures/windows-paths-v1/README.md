# Windows paths on cards (0.75.0)

Permission cards and sandbox cards whose paths are written as Windows writes
them, recorded from the real consent handler. Approvals looks only at the form
of a path, so these files are the same on every system. The rule is in
[Absolute paths](../../docs/contracts/consent-requester-v2.md#absolute-paths-0750).

- `tool-read.json`, `tool-write.json` and `tool-exec.json` each hold a
  `tool_permission` card, and `sandbox-escape.json` a `sandbox_escape` card with
  `always_programs` and two `worktrees`. Each file has the card twice: read and
  allowed on a `phone`, and on the desktop app of the same computer
  (`local_desktop`). Both hold what was filed (`file`), the card in the app
  (`get`), the answer (`answer`) and what the filing module reads afterwards
  (`requester_get`). The paths are the filed ones everywhere.
- `tool-write.json` names two files on a network share, so its `prompt` names
  the folder that holds both.
- `tool-exec.json` names the folder that the command runs in.
- On the phone, the sandbox card is answered with `always_programs` and
  `includeWorktrees: true`; on the desktop with `run_once`.
- `covered-folders.json` has permissions that cover a folder, as the phone reads
  them: the fact "Covers" says "… and everything in it" for `C:\…\garden\**` and
  for a whole drive, `C:\**`. A pattern that mixes both ways to write a path is
  shown as filed.
- `refusals.json` has one filing for each form that is refused, named after it.

All names, paths and ids are invented. To regenerate the files and `SHA256SUMS`,
run:

```sh
cargo run -p cingulate-vectors --example generate_windows_paths_vectors --locked
```

Append `-- --check` to compare without writing.
