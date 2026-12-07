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
test_bin=$1; shift
echo "Testing $test_bin"
probe() {
  local entry=$1 defaults=$2 key="$1-$2" logfile status
  logfile="$scratch/$key.log"
  (
    export LD_PRELOAD="$scratch/stack.so"
    export AFT_PROBE_SIGSEGV=1 AFT_PROBE_LOG="$logfile.probe"
    if [[ $entry != - ]]; then export AFT_PROBE_ENTRY_KIB=$entry; fi
    if [[ $defaults != - ]]; then export AFT_PROBE_DEFAULT_KIB=$defaults; fi
    timeout 240 "$test_bin" --exact systemverilog_outline_test::systemverilog_cached_grammar_outlines_and_zooms_the_design_offline --include-ignored --nocapture > "$logfile" 2>&1
  ) && status=0 || status=$?
  printf 'entry=%s KiB default=%s KiB exit=%s\n' "$entry" "$defaults" "$status"
  python3 - "$logfile" "$logfile.probe" <<'PY'
import collections, os, pathlib, re, subprocess, sys
probe = pathlib.Path(sys.argv[2]).read_text(errors='replace').splitlines() if pathlib.Path(sys.argv[2]).exists() else []
print('probe lines', len(probe), 'stack changes', sum('probe changed' in l for l in probe))
image = next((l.split(' image=')[1].split(' ')[0] for l in probe if 'PROBE SPAWN' in l and ' image=/' in l), '')
print('image', image)
tids = {}
spawn = {}
for l in probe:
    m = re.search(r'tid=(\d+) thread=(.*?) peak_kib=(\d+) size_kib=(\d+)', l)
    if m:
        old = tids.get(m[1], (0, '', 0))
        tids[m[1]] = (max(old[0], int(m[3])), m[2], int(m[4]))
    m = re.search(r'PROBE SPAWN tid=(\d+) size_kib=(\d+) .*?frames=(.*)', l)
    if m:
        spawn[m[1]] = [a for a in m[3].split(',') if a]
def where(addresses):
    if not addresses:
        return []
    out = subprocess.run(['addr2line', '-fe', image, '-C', *addresses], capture_output=True, text=True).stdout.splitlines()
    keep = []
    for name, loc in zip(out[::2], out[1::2]):
        if any(skip in loc for skip in ('/rustc/', '/library/std', 'stack.c')) or 'std::thread' in name:
            continue
        keep.append(f'{name[:160]} @ {loc.split("/crates/")[-1]}')
    return keep[:6]
for tid, (peak, name, size) in sorted(tids.items(), key=lambda kv: -kv[1][0])[:12]:
    print(f'  tid {tid} peak {peak:6d} KiB of {size:6d} KiB  name={name}')
    if peak >= 250 and not os.environ.get('AFT_PROBE_NO_SYMBOLS'):
        for frame in where(spawn.get(tid, [])):
            print('      spawned at', frame)
        deep = [l for l in probe if f'PROBE DEEP tid={tid} ' in l]
        if deep:
            last = deep[-1]
            print('     ', last.split(' frames=')[0])
            addrs = [a for a in last.split(' frames=')[1].split(',') if a]
            out = subprocess.run(['addr2line', '-fe', image, '-C', *addrs], capture_output=True, text=True).stdout.splitlines()
            shown, previous, repeats = 0, None, 0
            for name, loc in zip(out[::2], out[1::2]):
                if '/rustc/' in loc or 'stack.c' in loc:
                    continue
                row = f'{name[:150]} @ {loc.split("/crates/")[-1]}'
                if row == previous:
                    repeats += 1
                    continue
                if repeats:
                    print(f'          (x{repeats + 1})')
                previous, repeats = row, 0
                shown += 1
                if shown <= 70:
                    print('        ' + row)
            print('        frames total', len(addrs))
lines = pathlib.Path(sys.argv[1]).read_text(errors='replace').splitlines() + probe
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
for spec in "$@"; do probe "${spec%%:*}" "${spec##*:}"; done
