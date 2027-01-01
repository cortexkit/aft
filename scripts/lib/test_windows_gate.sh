#!/usr/bin/env bash
set -euo pipefail

script="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)/windows-gate.sh"
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }

test_non_windows_host_refuses_with_runon_windows_guidance() {
  local temp output code
  temp=$(mktemp -d)
  cat > "$temp/uname" <<'SH'
#!/bin/sh
printf 'Linux\n'
SH
  chmod +x "$temp/uname"
  set +e
  output=$(PATH="$temp:$PATH" bash "$script" --plan --filter search_index:: 2>&1)
  code=$?
  set -e
  rm -rf "$temp"
  [[ $code -eq 2 && "$output" == *'runon "windows"'* ]] || fail "${FUNCNAME[0]}"
  printf 'PASS: %s\n' "${FUNCNAME[0]}"
}

test_empty_test_run_is_rejected() {
  local temp output code
  temp=$(mktemp -d)
  cat > "$temp/uname" <<'SH'
#!/bin/sh
printf 'MINGW64_NT-10.0\n'
SH
  cat > "$temp/cygpath" <<'SH'
#!/bin/sh
for path do last=$path; done
printf '%s\n' "$last"
SH
  cat > "$temp/timeout" <<'SH'
#!/bin/sh
shift
exec "$@"
SH
  cat > "$temp/cargo" <<'SH'
#!/bin/sh
case " $* " in
  *gate_resolves_every_user_config_and_state_path_under_the_gate_homes*)
    printf 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' ;;
  *)
    printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 15 filtered out\n' ;;
esac
SH
  chmod +x "$temp/uname" "$temp/cygpath" "$temp/timeout" "$temp/cargo"
  set +e
  output=$(PATH="$temp:$PATH" bash "$script" --filter missing_test_name 2>&1)
  code=$?
  set -e
  rm -rf "$temp"
  [[ $code -ne 0 && "$output" == *'GATE ERROR: Zero tests executed'* && "$output" == *'GATE FAILED'* ]] || fail "${FUNCNAME[0]}"
  printf 'PASS: %s\n' "${FUNCNAME[0]}"
}

test_untracked_rust_changes_select_the_module_slice() {
  local temp output module
  temp=$(mktemp -d)
  cat > "$temp/uname" <<'SH'
#!/bin/sh
printf 'MINGW64_NT-10.0\n'
SH
  cat > "$temp/git" <<'SH'
#!/bin/sh
case "$1" in
  rev-parse) printf '0000000000000000000000000000000000000000\n' ;;
  diff) : ;;
  ls-files) printf '%s\0' crates/aft-edit/src/edit.rs crates/aft-github/src/gh_shim.rs crates/aft-index/src/search_index.rs crates/aft-inspect/src/lsp/mod.rs crates/aft-shell/src/bash_background/remote.rs crates/aft-tools/src/commands/grep.rs crates/aft-subc/src/subc/health.rs ;;
esac
SH
  chmod +x "$temp/uname" "$temp/git"
  output=$(PATH="$temp:$PATH" bash "$script" --plan 2>&1)
  for module in edit gh_shim search_index lsp bash_background commands subc; do
    [[ "$output" == *"--lib $module::"* ]] || fail "${FUNCNAME[0]} $module"
  done
  [[ "$output" == *'--lib subc:: -- --test-threads 4'* ]] || fail "${FUNCNAME[0]} library features"
  [[ "$output" == *'-p aft-subc --test health_status --features test-hooks'* ]] || fail "${FUNCNAME[0]} health harness"
  [[ "$output" == *'-p agent-file-tools -p aft-base -p aft-compress -p aft-db -p aft-documents -p aft-edit -p aft-engine -p aft-github -p aft-index -p aft-inspect -p aft-net -p aft-shell -p aft-tools -p aft-subc --lib'* ]] || fail "${FUNCNAME[0]} library owners"
  output=$(PATH="$temp:$PATH" bash "$script" --plan --test-target integration --features test-timing-hooks 2>&1)
  [[ "$output" == *'--test integration --features test-hooks --features test-timing-hooks'* ]] || fail "${FUNCNAME[0]} integration hooks"
  rm -rf "$temp"
  printf 'PASS: %s\n' "${FUNCNAME[0]}"
}

test_split_subc_targets_use_their_own_package() {
  local temp output suite
  temp=$(mktemp -d)
  cat > "$temp/uname" <<'SH'
#!/bin/sh
printf 'MINGW64_NT-10.0\n'
SH
  cat > "$temp/git" <<'SH'
#!/bin/sh
case "$1" in
  rev-parse) printf '0000000000000000000000000000000000000000\n' ;;
  diff) printf '%s\0' crates/aft-subc/tests/health_status/subc/health/tests.rs ;;
  ls-files) printf '%s\0' crates/aft-subc/tests/consent/subc/consent/tests.rs ;;
esac
SH
  chmod +x "$temp/uname" "$temp/git"
  output=$(PATH="$temp:$PATH" bash "$script" --plan 2>&1)
  for suite in consent health_status; do
    [[ "$output" == *"-p aft-subc --test $suite --features test-hooks"* ]] || fail "${FUNCNAME[0]} changed target $suite"
  done
  output=$(PATH="$temp:$PATH" bash "$script" --plan --test-target consent --filter card_check 2>&1)
  [[ "$output" == *'-p aft-subc --test consent --features test-hooks card_check'* ]] || fail "${FUNCNAME[0]} explicit target"
  rm -rf "$temp"
  printf 'PASS: %s\n' "${FUNCNAME[0]}"
}

test_split_subc_targets_follow_library_changes() {
  local temp output row path expected
  temp=$(mktemp -d)
  cat > "$temp/uname" <<'SH'
#!/bin/sh
printf 'MINGW64_NT-10.0\n'
SH
  cat > "$temp/git" <<'SH'
#!/bin/sh
case "$1" in
  rev-parse) printf '0000000000000000000000000000000000000000\n' ;;
  diff) printf '%s\0' "$CHANGED_LIBRARY_FILE" ;;
  ls-files) : ;;
esac
SH
  chmod +x "$temp/uname" "$temp/git"

  for row in \
    'crates/aft-subc/src/subc/consent.rs consent' \
    'crates/aft-subc/src/subc/consent/transport.rs consent' \
    'crates/aft-subc/src/subc/access_grants/sweep.rs consent' \
    'crates/aft-subc/src/subc/health.rs health_status' \
    'crates/aft-subc/src/subc/health/reply_tracking.rs health_status' \
    'crates/aft-subc/src/subc/push.rs health_status' \
    'crates/aft-subc/src/subc/perf_sweep.rs health_status' \
    'crates/aft-subc/src/subc/route_bind.rs both' \
    'crates/aft-subc/src/subc/test_root_fixture.rs both' \
    'crates/aft-subc/Cargo.toml both' \
    'crates/aft-base/src/config.rs both' 'crates/aft-compress/src/compress/mod.rs both' 'crates/aft-net/src/url_fetch.rs both'; do
    read -r path expected <<< "$row"
    output=$(CHANGED_LIBRARY_FILE="$path" PATH="$temp:$PATH" bash "$script" --plan 2>&1)
    if [[ "$expected" == consent || "$expected" == both ]]; then
      [[ "$output" == *'-p aft-subc --test consent --features test-hooks'* ]] || fail "${FUNCNAME[0]} missing consent for $path"
    else
      [[ "$output" != *'--test consent'* ]] || fail "${FUNCNAME[0]} unexpected consent for $path"
    fi
    if [[ "$expected" == health_status || "$expected" == both ]]; then
      [[ "$output" == *'-p aft-subc --test health_status --features test-hooks'* ]] || fail "${FUNCNAME[0]} missing health_status for $path"
    else
      [[ "$output" != *'--test health_status'* ]] || fail "${FUNCNAME[0]} unexpected health_status for $path"
    fi
    if [[ "$path" == crates/aft-subc/src/subc/* ]]; then
      [[ "$output" == *'--lib subc:: -- --test-threads 4'* ]] || fail "${FUNCNAME[0]} missing library slice for $path"
    fi
  done
  rm -rf "$temp"
  printf 'PASS: %s\n' "${FUNCNAME[0]}"
}

test_non_windows_host_refuses_with_runon_windows_guidance
test_empty_test_run_is_rejected
test_untracked_rust_changes_select_the_module_slice
test_split_subc_targets_use_their_own_package
test_split_subc_targets_follow_library_changes
