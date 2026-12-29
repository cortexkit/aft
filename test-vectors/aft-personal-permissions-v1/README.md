# Personal permission samples

These samples run through the OpenCode and Pi tool registrations with a fake
host and a real AFT binary. Paths in the recording use `/harness-fixture` for
the project and `/harness-outside` for the neighbouring checkout. The Pi files
record what the person sees, not the ordinary questions its adapter answers
without putting up a dialog. OpenCode files record the permission arguments it
hands to the host, including the `shell` action used in OpenCode 2.

To record against a built `target/debug/aft`, build the bridge and run:

```sh
bun run --cwd packages/aft-bridge build
AFT_WRITE_PERSONAL_PERMISSION_VECTORS=1 bun test packages/opencode-plugin/src/__tests__/e2e/personal-permission-vectors.test.ts packages/pi-plugin/src/__tests__/e2e/personal-permission-vectors.test.ts
```

Leave `AFT_WRITE_PERSONAL_PERMISSION_VECTORS` unset to compare without
overwriting the samples. Set `AFT_PERSONAL_VECTOR_BINARY` to use a different
local AFT binary or `AFT_PERSONAL_PERMISSION_VECTORS_DIR` to write the
recordings in a different directory. No fixture talks to GitHub: the fixture
`gh` can only return the existing comment, and a denied publishing call must
not invoke even that.

## Text sent to a running terminal

An OpenCode `bash_write` that contains printable text carries
`"terminal_text": true` in `cortexkit/harness-permission`, alongside `permission`
and `rules_only`. Treat it as a terminal-text marker, **not**
like an ordinary shell command. If the person's shell rules include a
restriction, a broad allow is not enough: ask about the text without offering
to save the answer, unless a terminal-text-specific rule applies. A specific
allow such as `bash_write terminal echo hello` can answer the question. With
only control input and named keys, AFT does not send this question. Never
infer the tag from the resource text; a command can have the same spelling.

## Commands the scanner could not read

For OpenCode, `permission: "shell"` with `exception: true` marks an
unreadable shell command. Apply the unreadable-command permission guard:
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
