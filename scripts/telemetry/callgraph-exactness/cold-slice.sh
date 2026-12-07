#!/usr/bin/env bash
# Run the ignored aft-index release test on pinned public Git sources, without
# running anything from the fixtures. Pass test executables built at the
# reference and candidate commits, both with --features test-hooks.
set -euo pipefail

if (( $# < 5 )); then
    echo "usage: $0 OUT REFERENCE CANDIDATE|- base|switch|profile FIXTURE..." >&2
    exit 2
fi
mkdir -p "$1"
out=$(realpath "$1")
reference=$(realpath "$2")
candidate=$3
if [[ $candidate != - ]]; then candidate=$(realpath "$candidate"); fi
mode=$4
shift 4
[[ $mode == base || $mode == switch || $mode == profile ]]

fetch() {
    local ref=$1
    echo "FETCH $repository $ref"
    timeout 6m git -C "$root" fetch --quiet --depth=1 origin "$ref"
    [[ $(git -C "$root" rev-parse 'FETCH_HEAD^{commit}') == "$ref" ]]
}

run() {
    local binary=$1 side=$2 status=0
    shift 2
    local log=$case_dir/$side.log
    echo "START $repository $mode $side threads=$threads"
    (
        while sleep 45; do echo "RUNNING $repository $mode $side"; done
    ) &
    local heartbeat=$!
    env TMPDIR="$case_dir" AFT_TEST_SLICE_ROOT="$root" \
        AFT_TEST_SLICE_THREADS="$threads" AFT_TEST_SLICE_STORE="$case_dir/$side-store" \
        "$@" timeout --kill-after=30s 30m "$binary" \
        data_layer::checkout::refresh_cost_measure::slice_measure::measure_cold_slice --exact --ignored --nocapture >"$log" 2>&1 || status=$?
    kill "$heartbeat" 2>/dev/null || true
    wait "$heartbeat" 2>/dev/null || true
    if (( status != 0 )); then
        echo "FAILED $repository $mode $side exit=$status"
        tail -n 40 "$log"
        return "$status"
    fi
    python3 - "$log" <<'PY'
from pathlib import Path
import sys

lines = Path(sys.argv[1]).read_text().splitlines()
prefixes = ("COLD ", "STAGE ", "SLICE ", "EXACTNESS ", "test result:")
for line in lines:
    if line.startswith(prefixes):
        print(line)
if not any(line.startswith("test result: ok. 1 passed;") for line in lines):
    sys.exit("The measurement must run exactly one test")
PY
}

for fixture in "$@"; do
    case $fixture in
        spring)
            repository=spring-projects/spring-framework threads=8
            base=fe00848be255db1455f0189d9ff28661f301be36
            older=abdcefb460fcbc1348ef04505a78381a2c69a643 after=$base
            ;;
        vscode)
            repository=microsoft/vscode threads=8
            base=0958016b2af9f09bb4257e0df4a95e2f90590f9f
            older=c1d66b6e47c9da4c768ce7f216da14e7e4ac06ff after=$base
            ;;
        dotnet)
            repository=dotnet/runtime threads=6
            base=60629d14374c56f1cb51819049ad1fa529307f8d
            older=4822e3c3aa77eb82b2fb33c9321f923cf11ddde6 after=5535e31a712343a63f5d7d796cd874e563e5ac14
            ;;
        openjdk)
            repository=openjdk/jdk threads=12
            base=6c48f4ed707bf0b15f9b6098de30db8aae6fa40f
            older=a9a271179d2a7952154b7509a999b100cc98b13c after=dfacda488bfbe2e11e8d607a6d08527710286982
            ;;
        neovim)
            repository=neovim/neovim threads=8
            base=49b853fb327f5f6b5c1bdb38d2e3b8026a4124eb
            older= after=
            ;;
        aft)
            repository=cortexkit/aft threads=8
            base=ea5431c1a4c8bce709a98c522587dee6989d0484
            older= after=
            ;;
        *) echo "Unknown fixture: $fixture" >&2; exit 2 ;;
    esac
    case_dir="$out/$fixture-$mode"
    mkdir "$case_dir"
    root="$case_dir/source"
    git init --quiet "$root"
    git -C "$root" remote add origin "https://github.com/$repository.git"
    start=$base end=$base
    if [[ $mode == switch ]]; then
        start=${older:?fixture has no switch baseline} end=$after
    fi
    fetch "$start"
    timeout 6m git -C "$root" checkout --quiet --detach "$start"
    run "$reference" start AFT_TEST_SLICE_PREPARE=1
    if [[ $start != "$end" ]]; then
        fetch "$end"
        timeout 6m git -C "$root" checkout --quiet --detach "$end"
    fi

    cp -a --reflink=auto "$case_dir/start-store" "$case_dir/reference-store"
    extra=()
    if [[ $mode == profile ]]; then extra+=(AFT_TEST_SLICE_PROFILE=1); fi
    if [[ $candidate != - ]]; then extra+=("AFT_TEST_SLICE_EXPORT=$case_dir/reference"); fi
    run "$reference" reference "${extra[@]}"
    if [[ $candidate != - ]]; then
        cp -a --reflink=auto "$case_dir/start-store" "$case_dir/candidate-store"
        run "$candidate" candidate "${extra[@]}" \
            "AFT_TEST_SLICE_EXPORT=$case_dir/candidate" "AFT_TEST_SLICE_REFERENCE=$case_dir/reference"
        # Compare the raw exports, including section identity,
        # version, item count, path keys, and every encoded resolution.
        diff --brief --recursive "$case_dir/reference" "$case_dir/candidate"
        echo "EXACTNESS identical raw bytes: $repository $mode $end"
    fi
    rm -rf -- "$root" "$case_dir/"{start,reference,candidate}-store \
        "$case_dir/"{reference,candidate}
done
