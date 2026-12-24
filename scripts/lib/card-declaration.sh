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
# AFT's own file formats that the card reads, as the program $candidate itself
# reports them. The placement gate compares it with aft/format-floor.json and
# refuses a card without it.
ck_aft_write_format_versions() {
  local staging="$1" card="$2" candidate="$3" formats
  formats="$("$candidate" --formats 2>/dev/null)" || formats=""
  if ! CK_FORMATS="$formats" python3 - > "$staging/$card.format-versions.json" 2>/dev/null <<'PY'
import json, os
stores = json.loads(os.environ["CK_FORMATS"])["stores"]
print(json.dumps({name: int(stores[name]) for name in ("backup_meta", "bash_task")}))
PY
  then
    rm -f "$staging/$card.format-versions.json"
    echo "stage-card: $card does not report its file format versions (--formats)" >&2
    return 1
  fi
}
