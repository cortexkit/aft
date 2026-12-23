#!/usr/bin/env bash
# Helpers for extracting a card's source and declaring the staged artifact.

ck_aft_card_revision() {
  local manifest
  manifest="$("$1" --manifest 2>/dev/null)" || return 0
  printf '%s' "$manifest" | python3 -c '
import json, re, sys
try:
    sha = json.load(sys.stdin).get("provenance", {}).get("build_git_sha", "")
    if isinstance(sha, str) and re.fullmatch(r"[0-9a-f]{40}", sha):
        print(sha)
except (ValueError, AttributeError):
    pass
' || true
}

ck_aft_declare_card() {
  local staging="$1" card="$2" hash="$3" revision="$4" stamp="$5"
  printf '%s  %s  %s\n' "$hash" "$card" "$stamp" > "$staging/ck-aft.current"
  if [ -n "$revision" ]; then
    printf 'stage=%s/%s\nrevision=%s\ndeclared_at=%s\n' \
      "$(cd "$staging" && pwd -P)" "$card" "$revision" "$stamp" > "$staging/aft.current"
  else
    rm -f "$staging/aft.current"
    echo "stage-card: card has no build revision; no aft.current revision declaration written" >&2
  fi
}

# Writes $staging/$card.format-versions.json: the highest version of each of
# AFT's own file formats that the card reads, from the source it was built
# from. The placement gate compares it with aft/format-floor.json and refuses
# a card without it.
ck_aft_write_format_versions() {
  local staging="$1" card="$2" revision="$3" source backup task
  source="$(git show "$revision:crates/aft-db/src/persisted_format.rs")" || return 1
  backup="$(printf '%s\n' "$source" | sed -nE 's/^pub const BACKUP_SCHEMA_VERSION: u32 = ([0-9]+);$/\1/p')"
  task="$(printf '%s\n' "$source" | sed -nE 's/^pub const BASH_TASK_SCHEMA_VERSION: u32 = ([0-9]+);$/\1/p')"
  if [ -z "$backup" ] || [ -z "$task" ]; then
    echo "stage-card: can't read the file format versions of $revision" >&2
    return 1
  fi
  printf '{"backup_meta": %s, "bash_task": %s}\n' "$backup" "$task" \
    > "$staging/$card.format-versions.json"
}
