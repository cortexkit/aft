# Claude Code and Codex → CortexKit → AFT smoke test

Run on a network-enabled **Linux x64 build server** as an ordinary user. Do
not run this on a workstation: it starts a separate CortexKit daemon. It needs
Bash, Git, curl, Python 3, Node.js (18+) and npm. On the build server run:

```sh
cargo build -p agent-file-tools --bin aft
AFT_BIN="${CARGO_TARGET_DIR:-target}/debug/aft" tests/claude-code-mcp/run.sh
```

`AFT_BIN` defaults to this checkout's `target/debug/aft`. Allow several minutes
for release downloads, npm installs and the CLI sessions, excluding the build.
The runner prints its elapsed time and reports the last log lines on failure.

The runner pins `@anthropic-ai/claude-code` to **2.1.80** and `@openai/codex` to
**0.180.0**. AFT comes from
the checkout; `ck`, `ck-subc` and `ck-subc-mcp` come from the same current
[public core release index](https://cortexkit.io/releases/v1/index.json). The
runner requires core **0.25.66** or newer for tool tag filtering, prints the
resolved version, and verifies every archive and executable SHA-256 from the
index. It does not run `ck setup` or use systemd.

The fixture supervises `subc-mcp`, `aft`, and `entorhinal` (Fonsos and Projects,
also fetched and verified from the release index). Without `entorhinal` the
gateway refuses to attach because `module_id 'entorhinal' is not registered`.
The runner passes `--config-store-root`
when launching `ck-subc`, just as the setup-generated service definition does.
Omitting that flag leaves project settings unavailable; the gateway then
refuses the shim with `MCP gateway settings need a daemon with project settings
(config.settings.projects/v1)`. The daemon's config store provides this
capability.

The real CLI uses the [documented MCP shim](https://docs.cortexkit.io/modules/subc-mcp#connect-an-app)
and a scripted Anthropic Messages server bound to `127.0.0.1`. It never uses a
real API key or account. The test checks the actual CLI's model requests for
exactly `search`, `outline`, `zoom`, `inspect`, `callgraph`, and `ast_search`
from AFT, with Claude's built-in `Read`, `Bash`, and `Grep` still present.
It checks fixture-specific tool results, a scope refusal for a sibling
file with no leaked contents, and a fresh result after stopping and starting
AFT through the service. Codex uses a custom loopback Responses provider with
a dummy API key and no account. Its actual model requests must include the same
six AFT tools beside its native command tool, and its `search` call must return
the fixture line through the Codex shim. Only the fixture project and MCP
tools are involved; the built-ins are not called. The throwaway home, Git
project, model exchange and daemon state are removed on exit. This is not
wired into CI.
