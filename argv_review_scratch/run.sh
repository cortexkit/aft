#!/usr/bin/env bash
set -eu
git log -1
mode=$1
scratch=$PWD/argv_review_scratch
(while sleep 50; do echo "$mode heartbeat $(date +%T)"; done) &
heartbeat=$!
trap 'kill "$heartbeat" 2>/dev/null || true' EXIT

if [ "$mode" = base ]; then
    set +e
    timeout 30m cargo test -p aft-shell --lib bun_argv_launcher_targets_reach_the_path_deny -- --nocapture > "$scratch/red.log" 2>&1
    red=$?
    set -e
    python3 -c 'from pathlib import Path; s=Path("argv_review_scratch/red.log").read_text(); print("\n".join(s.splitlines()[-26:])); assert "bun_argv_launcher_targets_reach_the_path_deny ... FAILED" in s and "1 failed" in s'
    test "$red" = 101
    echo 'Census checkout: dispatch base 656fac6cf655c46830cfb22a69ce0744aecb942e'
    baseline=$PWD/target/scratch/argv-review-base
    mkdir -p "$baseline"
    tar -xf "$scratch/base.tar.gz" -C "$baseline"
    cd "$baseline"
    export CARGO_TARGET_DIR="$baseline/target"
else
    cargo fmt --version
    cargo fmt --all -- --check
    echo 'Format passed'
    python3 scripts/check-file-sizes.py
    echo 'Running Bash permission unit tests'
    set +e
    timeout 35m cargo test -p aft-shell --lib bash_permissions > "$scratch/unit.log" 2>&1
    unit_rc=$?
    set -e
    python3 -c 'from pathlib import Path; s=Path("argv_review_scratch/unit.log").read_text(); print("\n".join(s.splitlines()[-45:]))'
    test "$unit_rc" = 0
    echo 'Running Bash permission integration tests'
    timeout 40m cargo test --features test-hooks -p agent-file-tools --test integration -- bash_permissions_test
fi

mkdir -p crates/aft-shell/examples
cp "$scratch/zz_census.rs" crates/aft-shell/examples/zz_census.rs
CENSUS_IN="$scratch/rows.jsonl" CENSUS_OUT="$scratch/$mode.tsv" timeout 30m cargo run -p aft-shell --example zz_census
wc -l "$scratch/$mode.tsv"

if [ "$mode" = head ]; then
    set +e
    echo 'Checking aft-shell tests on Windows GNU (warnings denied)'
    RUSTFLAGS="-D warnings -A deprecated" timeout 30m cargo check -p aft-shell --lib --tests --target x86_64-pc-windows-gnu
    echo "Windows aft-shell tests status=$?"
    echo 'Checking aft-shell library on Windows GNU (warnings denied)'
    RUSTFLAGS="-D warnings -A deprecated" timeout 20m cargo check -p aft-shell --lib --target x86_64-pc-windows-gnu
    shell_lib=$?
    echo "Windows aft-shell library status=$shell_lib"
    echo 'Checking agent-file-tools tests on Windows GNU (warnings denied)'
    RUSTFLAGS="-D warnings -A deprecated" timeout 30m cargo check -p agent-file-tools --tests --target x86_64-pc-windows-gnu --features test-hooks
    aft_tests=$?
    echo "Windows agent-file-tools tests status=$aft_tests"
    set -e
    test "$shell_lib" = 0 && test "$aft_tests" = 0
fi
