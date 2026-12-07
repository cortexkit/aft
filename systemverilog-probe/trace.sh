#!/usr/bin/env bash
set -euo pipefail
ulimit -c 0
git log -1 --oneline
scratch="$PWD/target/scratch/grammar-probe"
mkdir -p "$scratch" "$scratch/storage/grammars" "$scratch/root" "$scratch/home" "$scratch/cache"
export RUNNER_TEMP="$scratch" GITHUB_ENV="$scratch/env"
: > "$GITHUB_ENV"
timeout 240 python3 scripts/check-published-grammars.py --systemverilog-fixture
source "$GITHUB_ENV"
cp "$AFT_TEST_SYSTEMVERILOG_WASM" "$scratch/storage/grammars/"
cp crates/aft/tests/fixtures/systemverilog/* "$scratch/root/"
printf 'Theorem identity : True. Proof. exact I. Qed.\n' > "$scratch/root/proof.v"
cc -shared -fPIC -O2 -o "$scratch/stack.so" systemverilog-probe/stack.c -ldl -pthread
aft=$(python3 - "$1" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
paths = list(p.glob('aft')) + list(p.glob('build/agent-file-tools/*/out/aft'))
if paths:
    print(max(paths, key=lambda x:x.stat().st_mtime))
else:
    print(max((x for x in p.glob('deps/aft-*') if x.is_file() and x.stat().st_mode & 0o100), key=lambda x:x.stat().st_mtime))
PY
)
echo "Tracing $aft"
python3 - "$scratch" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1]); storage = p / 'storage'; root = p / 'root'
messages = [dict(id='config', command='configure', harness='opencode', project_root=str(root), storage_dir=str(storage), config=[dict(tier='user', source=str(storage/'aft.jsonc'), doc=json.dumps({'storage':{'cache_dir':None},'indexes':{'semantic':False}}))]),
            dict(id='outline-proof', command='tool_call', name='outline', arguments={'target': str(root/'proof.v')}),
            dict(id='outline-package', command='tool_call', name='outline', arguments={'target': str(root/'types_pkg.sv')}),
            dict(id='zoom-package', command='tool_call', name='zoom', arguments={'batch': [{'target': str(root/'types_pkg.sv'), 'symbols':'types_pkg::increment'}]})]
(p/'request.jsonl').write_text(''.join(json.dumps(msg)+'\n' for msg in messages))
PY

trace() {
   local kind=$1 size=$2 log="$scratch/trace-$1-$2.log"
  timeout 120 gdb -q -batch \
     -ex 'set pagination off' \
     -ex "set environment LD_PRELOAD $scratch/stack.so" \
     -ex "set environment AFT_PROBE_${kind}_KIB $size" \
     -ex "set environment HOME $scratch/home" \
     -ex "set environment AFT_CACHE_DIR $scratch/cache" \
     -ex "set environment AFT_TEST_GRAMMAR_STORAGE $scratch/storage" \
     -ex "set environment AFT_TEST_GRAMMAR_TRANSPORT_DIR $scratch/missing-downloads" \
     -ex 'set environment AFT_TEST_DISABLE_FILE_WATCHER 1' \
     -ex "run < $scratch/request.jsonl" \
     -ex 'bt' \
     --args "$aft" > "$log" 2>&1 || true
   printf '\n%s stack %s KiB\n' "$kind" "$size"
   python3 - "$log" <<'PY'
import pathlib, sys
rows = pathlib.Path(sys.argv[1]).read_text(errors='replace').splitlines()
for line in rows:
    if line.startswith(('Thread ', 'Program ', 'warning:', 'During ', 'No stack')) or (line.startswith('#') and any(part in line for part in ('egraph', 'grass', 'wasm', 'aft_parse', 'aft_index', 'aft_tools', 'rayon', 'segments', 'src/thread'))):
        print(line[:800])
    if line.startswith('{'):
        print(line[:200])
PY
}
trace ENTRY 896
printf '\nExact integration test, default workers at 896 KiB\n'
export AFT_TEST_SYSTEMVERILOG_WASM AFT_TEST_DIAG=1 CARGO_MANIFEST_DIR="$PWD/crates/aft"
timeout 180 gdb -q -batch \
  -ex 'set pagination off' \
  -ex 'set detach-on-fork off' \
  -ex 'set schedule-multiple on' \
  -ex "set environment LD_PRELOAD $scratch/stack.so" \
  -ex 'set environment AFT_PROBE_DEFAULT_KIB 896' \
  -ex 'run' -ex 'bt' \
  --args "$2" --exact systemverilog_outline_test::systemverilog_cached_grammar_outlines_and_zooms_the_design_offline --include-ignored --nocapture > "$scratch/exact.log" 2>&1 || true
python3 - "$scratch/exact.log" <<'PY'
import pathlib, sys
rows = pathlib.Path(sys.argv[1]).read_text(errors='replace').splitlines()
for line in rows:
    if line.startswith(('Thread ', 'Program ', 'warning:', 'During ', 'No stack', 'test result')) or (line.startswith('#') and any(part in line for part in ('cranelift', 'wasm', 'aft_parse', 'aft_index', 'aft_tools', 'rayon', 'thread'))):
        print(line[:700])
PY
