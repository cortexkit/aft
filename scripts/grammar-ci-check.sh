#!/usr/bin/env bash
# Shared checks for the native loader matrix and the archived Intel binaries.
set -euo pipefail

case "$1" in
  loader)
    args=(scripts/grammar-ci.py test loader grammar_)
    listing="$(python3 "${args[@]}" --list)"
    if [[ "$RUNNER_OS/$RUNNER_ARCH" == Windows/ARM64 ]]; then
      # Windows ARM omits the aft-tools grammar command tests; aft-index still runs.
      [[ "$listing" == *"grammar_state_messages_are_pinned: test"* ]] || { echo 'missing aft-index grammar loader tests' >&2; exit 1; }
    else
      [[ "$listing" == *"commands::grammar_tests::luau_s4_round4_non_luau_failures_preserve_main_search_contract: test"* ]] || { echo 'missing aft-tools grammar loader tests' >&2; exit 1; }
    fi
    python3 "${args[@]}"
    ;;
  hlsl)
    export AFT_TEST_HLSL_WASM="$RUNNER_TEMP/aft-hlsl.wasm"
    python_bin=python3
    if [[ "$RUNNER_OS" == Windows ]]; then
      python_bin=python
      AFT_TEST_HLSL_WASM="$(cygpath -m "$AFT_TEST_HLSL_WASM")"
    fi
    "$python_bin" - <<'PY'
import hashlib, json, os, time, urllib.error, urllib.request
from pathlib import Path

manifest = json.loads(Path('crates/aft-parse/src/grammar/manifest.json').read_text())
entry = next(entry for entry in manifest['grammars'] if entry['language'] == 'hlsl')
assert entry['url'].startswith('https://github.com/cortexkit/aft/releases/download/grammars-')
# Retry transient CDN errors, including 618 for an expired signed redirect.
for attempt in range(3):
    try:
        with urllib.request.urlopen(entry['url'], timeout=60) as response:
            body = response.read(entry['size'] + 1)
        break
    except urllib.error.HTTPError as error:
        if attempt == 2 or not (error.code >= 500 or error.code == 618):
            raise
    except urllib.error.URLError:
        if attempt == 2:
            raise
    time.sleep(10)

assert len(body) == entry['size'], (len(body), entry['size'])
assert hashlib.sha256(body).hexdigest() == entry['sha256'], 'HLSL grammar SHA-256 mismatch'
Path(os.environ['AFT_TEST_HLSL_WASM']).write_bytes(body)
print(f"Published HLSL grammar: SHA-256 and size ({len(body)} bytes) match")
PY

    test_name=commands::grammar_tests::hlsl::hlsl_outline_and_zoom_with_a_staged_grammar
    args=(scripts/grammar-ci.py test loader "$test_name" --exact --include-ignored)
    listing="$(python3 "${args[@]}" --list)"
    [[ "$listing" == *"$test_name: test"* ]] || { echo 'missing aft-tools HLSL outline and zoom test' >&2; exit 1; }
    python3 "${args[@]}"
    ;;
  publication)
    args=(scripts/grammar-ci.py test publication grammar_loader)
    listing="$(python3 "${args[@]}" --list)"
    [[ "$listing" == *"grammar_loader_two_processes_publish_without_storage_retry: test"* ]] || { echo 'missing grammar-loader concurrent publication test' >&2; exit 1; }
    python3 "${args[@]}"
    ;;
  luau)
    if [[ "$RUNNER_OS" != macOS ]]; then
      export AFT_S4_NO_LUAU_PARITY=luau-ci
    fi
    args=(scripts/grammar-ci.py test luau luau_s)
    listing="$(python3 "${args[@]}" --list)"
    [[ "$listing" == *"luau::tests::luau_s3_symbols_and_content_record_use_the_builtin_extraction_path: test"* ]] || { echo 'missing aft-index Luau extraction tests' >&2; exit 1; }
    [[ "$listing" == *"inspect::scanners::complexity::luau_s3_complexity_spec_scores_the_fixture: test"* ]] || { echo 'missing aft-inspect Luau complexity test' >&2; exit 1; }
    [[ "$listing" == *"commands::grammar_tests::luau_s4_round4_non_luau_failures_preserve_main_search_contract: test"* ]] || { echo 'missing aft-tools Luau extraction tests' >&2; exit 1; }
    python3 "${args[@]}"
    ;;
  hardened)
    if [[ -z "${AFT_GRAMMAR_ARTIFACT_DIR:-}" ]]; then
      cargo build --features wasm-grammars --locked -p agent-file-tools --bin aft
    fi
    smoke="$PWD/target/grammar-hardened-smoke"
    mkdir -p "$smoke/storage/grammars" "$smoke/home" "$smoke/config" "$smoke/cache" "$smoke/state" "$smoke/data" "$smoke/tmp"
    hash="$(python3 -c 'import json; print(next(e["sha256"] for e in json.load(open("crates/aft-parse/src/grammar/manifest.json"))["grammars"] if e["language"] == "luau"))')"
    cp "crates/aft/tests/fixtures/grammars/$hash.wasm" "$smoke/storage/grammars/"
    cp "${AFT_GRAMMAR_ARTIFACT_DIR:-target/debug}/aft" "$smoke/aft"
    codesign --force --sign - --identifier ck-aft -o runtime --entitlements scripts/ck-aft.entitlements.plist "$smoke/aft"
    sandbox-exec -p '(version 1) (allow default) (deny network*)' env -u AFT_STORAGE_DIR -u AFT_CACHE_DIR HOME="$smoke/home" XDG_CONFIG_HOME="$smoke/config" XDG_CACHE_HOME="$smoke/cache" XDG_STATE_HOME="$smoke/state" XDG_DATA_HOME="$smoke/data" TMPDIR="$smoke/tmp" "$smoke/aft" grammar-smoke --storage-dir "$smoke/storage" --file "$PWD/grammars/corpus/features.luau" > "$smoke/result.json"
    python3 -c 'import json,sys; v=json.load(open(sys.argv[1])); assert v["engine_target"] == "pulley"; assert not v["test_seams"]; assert v["tree"].startswith("(chunk ")' "$smoke/result.json"
    ;;
  dependencies)
    cargo tree --features wasm-grammars --locked -p agent-file-tools -e features > grammar-features.txt
    cargo tree --features wasm-grammars --locked -p agent-file-tools --prefix none > grammar-dependencies.txt
    python3 - <<'PY'
from pathlib import Path
import re
features = Path('grammar-features.txt').read_text()
assert 'wasmtime feature "cache"' not in features
assert 'wasmtime feature "component-model"' not in features
dependencies = Path('grammar-dependencies.txt').read_text()
assert set(re.findall(r'^wasmtime v(\S+)', dependencies, re.M)) == {'36.0.20'}
print('Wasmtime 36.0.20 only; cache and component-model features absent')
PY
    ;;
  *)
    echo "Unknown grammar check: $1" >&2
    exit 2
    ;;
esac
