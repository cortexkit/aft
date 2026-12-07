#!/usr/bin/env bash
set -euo pipefail
ulimit -c 0
git log -1 --oneline
scratch="$PWD/target/scratch/grammar-probe"
mkdir -p "$scratch"
export RUNNER_TEMP="$scratch" GITHUB_ENV="$scratch/env"
: > "$GITHUB_ENV"
timeout 240 python3 scripts/check-published-grammars.py --systemverilog-fixture
source "$GITHUB_ENV"
export AFT_TEST_SYSTEMVERILOG_WASM AFT_TEST_DIAG=1
export CARGO_MANIFEST_DIR="$PWD/crates/aft"
cc -shared -fPIC -O2 -o "$scratch/stack.so" systemverilog-probe/stack.c -ldl -pthread
target="${CARGO_TARGET_DIR:-$PWD/target}"
test_bin=$(python3 - "$target" "$@" <<'PY'
import os, pathlib, sys
if len(sys.argv) > 2 and pathlib.Path(sys.argv[2]).is_file():
    print(sys.argv[2])
else:
    path = pathlib.Path(sys.argv[1]) / 'debug'
    paths = list(path.glob('deps/integration-*')) + list(path.glob('build/agent-file-tools/*/out/integration-*'))
    print(max((x for x in paths if x.is_file() and os.access(x, os.X_OK)), key=lambda x:x.stat().st_mtime))
PY
)
echo "Testing $test_bin"
probe() {
  local entry=$1 defaults=$2 key="$1-$2" logfile status
  logfile="$scratch/$key.log"
  (
    export LD_PRELOAD="$scratch/stack.so"
    export AFT_PROBE_SIGSEGV=1
    if [[ $entry != - ]]; then export AFT_PROBE_ENTRY_KIB=$entry; fi
    if [[ $defaults != - ]]; then export AFT_PROBE_DEFAULT_KIB=$defaults; fi
    timeout 240 "$test_bin" --exact systemverilog_outline_test::systemverilog_cached_grammar_outlines_and_zooms_the_design_offline --include-ignored --nocapture > "$logfile" 2>&1
  ) && status=0 || status=$?
  printf 'entry=%s KiB default=%s KiB exit=%s\n' "$entry" "$defaults" "$status"
  python3 - "$logfile" <<'PY'
import pathlib, subprocess, sys
lines = pathlib.Path(sys.argv[1]).read_text(errors='replace').splitlines()
for line in [line for line in lines if any(s in line for s in ('overflow', 'EOF', 'test result:', 'diagnostic', 'stderr saved', 'panic', 'cannot deploy', 'must be set', 'PROBE CRASH'))][-25:]:
    print(line)
images = [l.split(' image=')[-1] for l in lines if 'PROBE CRASH' in l]
addresses = [l.split('PROBE FRAME ')[-1] for l in lines if 'PROBE FRAME ' in l]
if images and addresses:
    s = subprocess.check_output(['addr2line', '-fe', images[-1], '-C', *addresses]).decode().splitlines()
    for i, (name, loc) in enumerate(zip(s[::2], s[1::2])):
        if i < 10 or 'egraph' not in loc and any(t in name.lower() for t in ('wasm', 'aft', 'rayon', 'tree_sitter', 'thread')):
            print(i, name[:200], loc)
PY
}
probe - 896
