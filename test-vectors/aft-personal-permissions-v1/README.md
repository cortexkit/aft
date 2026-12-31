# Personal permission samples

These are frozen AFT 0.82.0 recordings from OpenCode and Pi tool registrations
with a fake host and a real AFT binary. Paths use `/harness-fixture` for the
project and `/harness-outside` for the neighbouring checkout.
The recorded JSON is the version at commit
`8d2242dfdb565feec578082cc471ed2d8a7b1250`. There is no live recorder.

- Each `opencode/*.json` file records the permission arguments for the named
  case, including the OpenCode 2 `shell` action. Rust replays these files in
  `personal_trial_opencode_plugin_vectors`.
- Each `pi/*.json` file records what the person sees in the named case, not
  the ordinary questions answered without a dialog. Rust replays these files
  in `personal_trial_pi_plugin_vectors`.

Both tests live in
[`personal/vectors.rs`](../../crates/aft/tests/integration/subc_bridge_test/personal/vectors.rs).
No fixture talks to GitHub. The fixture `gh` can only return the existing
comment, and a denied publishing call must not invoke even that.

## Text sent to a running terminal

An OpenCode `bash_write` that contains printable text carries
`"about": "terminal_text"` in `cortexkit/harness-permission`, beside
`permission`. Don't treat it like an ordinary shell command. If the person's shell rules include a
restriction, a broad allow is not enough: ask about the text without offering
to save the answer, unless a terminal-text-specific rule applies. A specific
allow such as `bash_write terminal echo hello` can answer the question. With
only control input and named keys, AFT does not send this question. Never
infer the tag from the resource text; a command can have the same spelling.

## Commands the scanner could not read

`"about": "unreadable_command"` marks a shell command that AFT couldn't read
completely. For OpenCode, apply the unreadable-command permission guard:
a broad allow must not silently answer this question when command-specific
rules cannot be compared. Preserve any matching deny and ask when the guard
requires it; do not treat the scanner's `*` as a parsed command. The fixtures
exercise a broad allow alone and a broad allow with a shell restriction. Pi
receives the same marker with `permission: "bash"` and uses the exception's
dialog, including the PowerShell title and exact command text where provided.

## Search of another checkout

Before outside approval, AFT may find a `.git` entry by checking its metadata,
but it doesn't start Git in the other checkout. A normal repository or linked
worktree names the same root as the installed OpenCode plugin. A repository
that depends on `core.worktree` or a bare repository may instead name the
target's folder.

## Paths blocked by the sandbox

The OpenCode plugin's `closed.json` records an ordinary `read` question before
the sandbox rejects the path. On a personal route the sandbox rejection comes
first: nothing about a path denied by the sandbox should be offered for approval.
The replay checks that there are no questions for this case.
