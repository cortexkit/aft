#!/usr/bin/env bash
# Record the checkout before the release updates version files from the tag.
set -euo pipefail
sha="${AFT_BUILD_GIT_SHA:-}"
if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  reason=not_a_git_checkout
elif ! status="$(git status --porcelain)"; then
  reason=unknown
elif [ -n "$status" ]; then
  reason=dirty_tree
elif [ -z "$sha" ] && ! sha="$(git rev-parse HEAD)"; then
  reason=unknown
else
  reason=""
fi
printf 'AFT_BUILD_GIT_SHA=%s\nAFT_BUILD_GIT_SHA_ABSENCE_REASON=%s\n' "$sha" "$reason" >> "$GITHUB_ENV"
