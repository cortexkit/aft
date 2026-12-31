#!/usr/bin/env bash
# Exercise the production stored grammar and Luau outline under the signed
# binary, offline and without test seams. Used by daemon staging and release tests.
# Usage: ck_aft_smoke_grammar <binary> <error-prefix>
ck_aft_smoke_grammar() (
  local binary="$1" prefix="$2" repo work hash
  repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)" || return 1
  mkdir -p "$repo/target/scratch" || return 1
  work="$(mktemp -d "$repo/target/scratch/grammar-smoke.XXXXXX")" || return 1
  trap 'rm -rf "$work"' EXIT
  hash="$(python3 -c 'import json,sys; print(next(e["sha256"] for e in json.load(open(sys.argv[1]))["grammars"] if e["language"] == "luau"))' "$repo/crates/aft-parse/src/grammar/manifest.json")" || return 1
  mkdir -p "$work/storage/grammars" "$work/home" "$work/config" "$work/cache" "$work/state" "$work/data" "$work/tmp" || return 1
  cp "$repo/crates/aft/tests/fixtures/grammars/$hash.wasm" "$work/storage/grammars/$hash.wasm" || return 1

  echo "==> smoke: pinned grammar compile under the signed binary (offline)"
  if ! sandbox-exec -p '(version 1) (allow default) (deny network*)' env \
      -u AFT_STORAGE_DIR -u AFT_CACHE_DIR -u AFT_TEST_GRAMMAR_MANIFEST \
      -u AFT_TEST_GRAMMAR_STORAGE -u AFT_TEST_GRAMMAR_QUERIES -u AFT_TEST_GRAMMAR_FAULT \
      -u AFT_TEST_GRAMMAR_TRANSPORT_FILE -u AFT_TEST_GRAMMAR_CLOCK_FILE \
      -u AFT_TEST_GRAMMAR_EXTRACTOR_VERSION \
      HOME="$work/home" XDG_CONFIG_HOME="$work/config" \
      XDG_CACHE_HOME="$work/cache" XDG_STATE_HOME="$work/state" \
      XDG_DATA_HOME="$work/data" TMPDIR="$work/tmp" \
      "$binary" grammar-smoke --storage-dir "$work/storage" > "$work/result.json"; then
    echo "$prefix: signed grammar load failed" >&2
    return 1
  fi
  if ! python3 -c 'import json,sys; v=json.load(open(sys.argv[1])); assert not v["test_seams"]; assert v["engine_target"] == "pulley"; assert v["hash"] == sys.argv[2]; assert v["tree"].startswith("(chunk ")' "$work/result.json" "$hash"; then
    echo "$prefix: grammar smoke did not verify the production grammar on Pulley" >&2
    return 1
  fi
  echo "    smoke: production grammar $hash loaded on Pulley without test seams"
  echo "==> smoke: Luau outline under the signed binary (offline)"
  mkdir -p "$work/project" || return 1
  cp "$repo/crates/aft/tests/fixtures/grammars/smoke.luau" "$work/project/smoke.luau" || return 1
  if ! PYTHONDONTWRITEBYTECODE=1 python3 "$repo/scripts/lib/shipped_aft_smoke.py" grammar "$binary" "$work" --offline; then
    echo "$prefix: signed Luau outline failed" >&2
    return 1
  fi
)
