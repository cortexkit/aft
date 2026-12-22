# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub. On this repository's
**Security** tab, choose
[Report a vulnerability](https://github.com/cortexkit/aft/security/advisories/new).
Don't open a public issue, pull request or discussion for a vulnerability that
isn't fixed yet.

Include the version of AFT, the host (OpenCode, Pi or CortexKit), the platform,
the steps to reproduce it and what an attacker gains. Remove keys, tokens and
private code from logs and examples.

## What AFT can do

AFT gives a coding agent its tools: it reads, edits and searches files and runs
shell commands. It runs with your user account's rights.

- **Stored on your computer:** search indexes, copies of files for undo, and the
  output of shell commands, in `~/.local/share/cortexkit/aft/` (on Windows
  `%LOCALAPPDATA%\cortexkit\aft\`). They aren't encrypted, so protect the
  computer's disk.
- **Sent elsewhere:** with the default settings, embeddings for the semantic
  search are made on your computer. If you set a remote endpoint for embeddings
  or reranking, the text to embed or rank goes there. AFT also downloads its own
  binary, language servers, grammars and the embedding model when they are needed.

## What it defends

- **Settings from a repository you cloned.** Project settings can make AFT
  stricter, not looser. They can't choose programs that AFT starts for language
  servers or for the shell environment, set an embedding or reranking service,
  turn on GitHub access or remote builds, or weaken the sandbox. Output filters
  from a project run only after you trust that project.
- **Shell commands in a sandbox.** Four levels exist: `off`, `credentials`,
  `standard` and `strict`. Main agents and standalone use start with `off`,
  CortexKit workers with `standard`, and untrusted connections always get
  `strict`. If a level that you require can't be enforced, the command doesn't
  run. What each level covers differs between macOS, Linux and Windows; see
  [Native command sandbox](docs/config.md#native-command-sandbox).
- **Files outside the project.** By default, AFT asks before a file tool uses
  them. Links are resolved first, so a link inside the project isn't a way out.

## What it doesn't defend

- With the sandbox `off`, a shell command can do everything that you can do.
  The host's permission prompts are the only check then.
- Programs that run as the same user can read AFT's data.
- Text in files, web pages and issues can try to influence a model. AFT can't
  tell a good instruction from a bad one; it can only limit what a tool may do.
- The `gh` shim governs GitHub commands that go through it. It isn't a boundary
  for a program that calls GitHub in another way; see
  [the gh shim](docs/gh-shim.md).

Report problems in OpenCode, Pi or a CortexKit module itself to that project.
