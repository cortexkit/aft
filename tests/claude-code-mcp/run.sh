#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $(uname -s) != Linux || $(uname -m) != x86_64 ]]; then
  echo 'Run this test only on a Linux x64 build server.' >&2
  exit 2
fi

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$here/../.." && pwd -P)
aft=$(realpath -m -- "${AFT_BIN:-$repo/target/debug/aft}")
if [[ ! -x $aft ]]; then
  echo "AFT is not executable: $aft (build aft or set AFT_BIN)" >&2
  exit 2
fi

claude_version=2.1.80
codex_version=0.180.0
started=$SECONDS
mkdir -p "$repo/target"
# Keep the sibling file outside both the project and temporary-file exemptions.
rig=$(mktemp -d "$repo/target/claude-code-mcp.XXXXXXXX")
home=$rig/home
project=$rig/project
bin=$rig/bin
daemon_pid=
model_pid=
phase=setup

# ck discovers external commands such as ck-subc-mcp on PATH, not beside ck.
isolated_env=(env -i PATH="$bin:$PATH" HOME="$home" XDG_CONFIG_HOME="$home/config"
  XDG_DATA_HOME="$home/data" XDG_STATE_HOME="$home/state"
  XDG_CACHE_HOME="$home/cache" XDG_RUNTIME_DIR="$home/runtime"
  TMPDIR="$rig/tmp" GIT_CONFIG_NOSYSTEM=1 CI=1 LC_ALL=C.UTF-8)

isolated() { "${isolated_env[@]}" "$@"; }
ck() { isolated timeout 10s "$bin/ck" "$@"; }
pass() { printf 'PASS %s\n' "$*"; }

stop_pid() {
  local pid=$1 i
  [[ -n $pid ]] || return 0
  kill -TERM "$pid" 2>/dev/null || true
  for ((i=0; i<50; i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      return 0
    fi
    sleep 0.1
  done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  set +e
  if ((rc != 0)); then
    printf 'FAIL %s (exit %s)\n' "$phase" "$rc" >&2
    # Print the CLI failure before the daemon logs, which can be much longer.
    for file in "$rig"/codex{,-events,-model,-npm}.log "$rig"/*.log "$home"/{runtime,data/cortexkit/run}/logs/subc.*.log; do
      [[ -f $file ]] || continue
      printf '\n--- %s ---\n' "${file##*/}" >&2
      tail -n 20 -- "$file" >&2
    done
    for file in "$rig"/claude-*.jsonl; do
      [[ -s $file ]] || continue
      printf '\n--- %s (last 4 KiB) ---\n' "${file##*/}" >&2
      tail -c 4096 -- "$file" >&2
    done
    if [[ -n $daemon_pid ]]; then
      for module in subc-mcp aft entorhinal; do
        printf '\n--- %s logs ---\n' "$module" >&2
        ck module logs "$module" -n 20 >&2 || true
      done
    fi
  fi
  stop_pid "$model_pid"
  stop_pid "$daemon_pid"
  cd /
  rm -rf -- "$rig"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$home"/{config/cortexkit,data,state,cache,runtime} "$rig/tmp" "$project/src"
chmod 0700 "$home/runtime"
cp "$here"/fixture/*.ts "$project/src/"
printf 'export const privateViridianCompass = "off-limits";\n' > "$rig/outside.ts"
cd -- "$project"
isolated git init --quiet
isolated git add src
isolated git -c user.name='MCP fixture' -c user.email=fixture@example.invalid \
  commit --quiet -m fixture

phase='download CortexKit core and project resolver'
isolated python3 "$here/fetch-core.py" "$bin"
printf 'AFT: '
isolated "$aft" --version

phase='configure and launch CortexKit service'
isolated python3 - "$bin" "$aft" > "$home/config/cortexkit/subc.jsonc" <<'PY'
import json
import os
import sys

print(json.dumps({
    "version": 1,
    "port": 0,
    "storage": {"backend": "sqlite", "data_home": os.environ["XDG_DATA_HOME"]},
    "modules": {
        "subc-mcp": {"program": sys.argv[1] + "/ck-subc-mcp", "args": ["module"],
                     "reserved": True, "registration_channel": True},
        "entorhinal": {"program": sys.argv[1] + "/ck-entorhinal", "reserved": True,
                       "registration_channel": True},
        "aft": {"program": sys.argv[2], "reserved": True, "registration_channel": True},
    },
}, indent=2))
PY
# Setup passes this flag in the service definition. The settings store enables
# the daemon's project-settings capability, which the MCP gateway requires.
"${isolated_env[@]}" "$bin/ck-subc" --config-store-root "$home/data/cortexkit/config-store" \
  </dev/null > "$rig/daemon.log" 2>&1 &
daemon_pid=$!

wait_for_module() {
  local module=$1 deadline=$((SECONDS + 45))
  local log=$rig/$module-catalog.log
  until ck catalog "$module" > "$log" 2>&1 \
    && awk -v id="$module" '$1 == id && $3 == "ready" { ready = 1 } END { exit !ready }' "$log"; do
    kill -0 "$daemon_pid" 2>/dev/null && ((SECONDS < deadline)) || return 1
    sleep 0.25
  done
}

phase='wait for the project resolver, AFT and the MCP gateway'
wait_for_module entorhinal
wait_for_module aft
deadline=$((SECONDS + 30))
until ck health subc-mcp > "$rig/gateway-health.log" 2>&1; do
  if ! kill -0 "$daemon_pid" 2>/dev/null || ((SECONDS >= deadline)); then
    exit 1
  fi
  sleep 0.25
done
ck --json daemon > "$rig/daemon.json"
isolated python3 -c 'import json, sys; print(*json.load(sys.stdin)["capabilities"], sep="\n")' \
  < "$rig/daemon.json" > "$rig/daemon-capabilities.log"
ck module list > "$rig/modules.log" 2>&1

phase='install Claude Code'
: > "$home/npm-user.conf"
: > "$home/npm-global.conf"
isolated timeout 150s npm install --prefix "$home/claude" --no-audit --no-fund --ignore-scripts \
  --userconfig "$home/npm-user.conf" --globalconfig "$home/npm-global.conf" --cache "$home/cache/npm" \
  --registry https://registry.npmjs.org/ "@anthropic-ai/claude-code@$claude_version" \
  > "$rig/npm.log" 2>&1
claude=$home/claude/node_modules/.bin/claude

phase='start the loopback model'
"${isolated_env[@]}" python3 -Bu "$here/model.py" "$rig" > "$rig/model.log" 2>&1 &
model_pid=$!
deadline=$((SECONDS + 10))
until [[ -s $rig/model-url ]]; do
  if ! kill -0 "$model_pid" 2>/dev/null || ((SECONDS >= deadline)); then
    exit 1
  fi
  sleep 0.1
done
read -r model_url < "$rig/model-url"

claude_local() {
  # An account-less CLI uses only the fake Messages endpoint; any proxied
  # non-loopback HTTP(S) traffic goes to the same rejecting stand-in.
  isolated env ANTHROPIC_API_KEY=not-a-real-api-key ANTHROPIC_BASE_URL="$model_url" \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 ENABLE_TOOL_SEARCH=false \
    HTTP_PROXY="$model_url" HTTPS_PROXY="$model_url" NO_PROXY=127.0.0.1 \
    timeout -k 5s 120s "$claude" "$@"
}

phase='register CortexKit in Claude Code'
claude_local --version
claude_local mcp add ck -- "$bin/ck" subc-mcp shim --harness claude-code > "$rig/mcp-add.log" 2>&1

run_claude() {
  local scenario=$1
  claude_local --print --verbose --output-format stream-json --no-session-persistence \
    --debug-file "$rig/claude-$scenario-debug.log" \
    --model claude-sonnet-4-6 --max-turns 10 \
    --allowedTools 'mcp__ck__*' -- "CortexKit MCP smoke test: $scenario" </dev/null \
    > "$rig/claude-$scenario.jsonl" 2> "$rig/claude-$scenario.log"
  isolated python3 -B "$here/scenario.py" "$rig" "$scenario"
}

phase='Claude Code initial tool calls'
run_claude initial

phase='stop and start AFT'
ck module stop aft > "$rig/lifecycle.log" 2>&1
deadline=$((SECONDS + 30))
until ck module list > "$rig/aft-stop.log" 2>&1 \
  && awk '$1 == "aft" && ($2 == "disabled" || $2 == "stopped") { stopped = 1 }
          END { exit !stopped }' "$rig/aft-stop.log"; do
  if ! kill -0 "$daemon_pid" 2>/dev/null || ((SECONDS >= deadline)); then
    exit 1
  fi
  sleep 0.25
done
ck module start aft >> "$rig/lifecycle.log" 2>&1
wait_for_module aft
pass 'CortexKit stopped and started the AFT module'

phase='Claude Code tool call after AFT restart'
run_claude restarted
stop_pid "$model_pid"
model_pid=

phase='install Codex CLI'
isolated timeout 150s npm install --prefix "$home/codex" --no-audit --no-fund --ignore-scripts \
  --userconfig "$home/npm-user.conf" --globalconfig "$home/npm-global.conf" --cache "$home/cache/npm" \
  --registry https://registry.npmjs.org/ "@openai/codex@$codex_version" > "$rig/codex-npm.log" 2>&1
codex=$home/codex/node_modules/.bin/codex
isolated "$codex" --version

phase='start the loopback Codex model'
"${isolated_env[@]}" python3 -Bu "$here/codex-model.py" "$rig" > "$rig/codex-model.log" 2>&1 &
model_pid=$!
deadline=$((SECONDS + 10))
until [[ -s $rig/codex-model-url ]]; do
  if ! kill -0 "$model_pid" 2>/dev/null || ((SECONDS >= deadline)); then
    exit 1
  fi
  sleep 0.1
done
read -r codex_url < "$rig/codex-model-url"

phase='Codex catalog and tool call'
mkdir -p "$home/.codex"
isolated python3 - "$bin/ck" "$codex_url" > "$home/.codex/config.toml" <<'PY'
import json
import sys

print(f'''model_provider = "fixture"
model = "cortexkit-fixture"
approval_policy = "never"
web_search = "disabled"
check_for_update_on_startup = false

[model_providers.fixture]
name = "Fixture"
base_url = {json.dumps(sys.argv[2] + "/v1")}
wire_api = "responses"
env_key = "FIXTURE_API_KEY"
requires_openai_auth = false

[mcp_servers.ck]
command = {json.dumps(sys.argv[1])}
args = ["subc-mcp", "shim", "--harness", "codex"]
env_vars = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR"]
required = true
omit_tools_from = ["deferred"]
''')
PY
isolated env FIXTURE_API_KEY=not-a-real-api-key CODEX_HOME="$home/.codex" \
  HTTP_PROXY="$codex_url" HTTPS_PROXY="$codex_url" ALL_PROXY="$codex_url" NO_PROXY=127.0.0.1 \
  timeout -k 5s 120s "$codex" exec --sandbox read-only --ephemeral --json \
  --output-last-message "$rig/codex-final.txt" 'CortexKit MCP smoke test: codex' \
  </dev/null > "$rig/codex-events.log" 2> "$rig/codex.log"
if [[ $(<"$rig/codex-final.txt") != 'CortexKit MCP smoke test complete: codex' ]]; then
  echo 'Codex did not return the loopback model completion.' >&2
  exit 1
fi
pass 'Codex advertised exactly the six AFT tools and returned the fixture source line'
printf 'All Claude Code and Codex MCP checks passed in %ss.\n' "$((SECONDS - started))"
