# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub. On this repository's
**Security** tab, choose
[Report a vulnerability](https://github.com/cortexkit/aft/security/advisories/new).
Don't open a public issue, pull request or discussion for a vulnerability that
isn't fixed yet.

Include the AFT and CortexKit versions, your platform, the steps to reproduce
the problem, and its impact. If diagnostics help, run `ck doctor --issue` and
attach the report privately. Remove keys, tokens and private code before sharing.

## What AFT can do

AFT gives a coding agent its tools through CortexKit. It reads, edits and
searches files and runs shell commands. It runs with your user account's rights.

- **Stored on your computer:** search indexes, copies of files for undo, and the
  output of shell commands, in `~/.local/share/cortexkit/aft/` (on Windows
  `%LOCALAPPDATA%\cortexkit\aft\`). They aren't encrypted, so protect the
  computer's disk.
- **Sent elsewhere:** with the default settings, embeddings for the semantic
  search are made on your computer. If you set a remote endpoint for embeddings
  or reranking, the text to embed or rank goes there. CortexKit installs the AFT
  binary. AFT can download language servers, grammars and the embedding model
  when needed.

## What it defends

- **Settings from a repository you cloned.** Project settings can make AFT
  stricter, not looser. They can't choose programs that AFT starts for language
  servers or for the shell environment, set an embedding or reranking service,
  turn on GitHub access or remote builds, or weaken the sandbox. Output filters
  from a project run only after you trust that project.
- **Shell commands in a sandbox.** Four levels exist: `off`, `credentials`,
  `standard` and `strict`. The default is `standard` for CortexKit workers.
  For a main agent that can ask CortexKit to run outside the sandbox, it is
  `credentials`; for other trusted sessions it is `off`. Untrusted connections
  always use `strict`. If a required level can't be enforced, the command
  doesn't run. See [Native command sandbox](docs/config.md#native-command-sandbox)
  for what each level covers on macOS, Linux and Windows.
- **Files outside the project.** By default, AFT asks before a file tool uses
  them. Links are resolved first, so a link inside the project isn't a way out.

## What it doesn't defend

- With the sandbox `off`, a shell command can do everything that you can do.
  Permission checks still apply.
- Programs that run as the same user can read AFT's data.
- Text in files, web pages and issues can try to influence a model. AFT can't
  tell a good instruction from a bad one; it can only limit what a tool may do.
- The `gh` shim governs GitHub commands that go through it. It isn't a boundary
  for a program that calls GitHub in another way; see
  [the gh shim](docs/gh-shim.md).

Report problems in another CortexKit module to that module's maintainers.
