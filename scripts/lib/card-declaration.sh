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
