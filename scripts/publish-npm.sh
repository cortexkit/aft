#!/usr/bin/env bash
# Publishes the npm packages in the given folders, one after another:
#   publish-npm.sh <package folder>...
# A version that npm already shows is skipped, so a release's job can be repeated.
# npm reviews each new version for some minutes, sometimes longer, before it shows it.
# Until then it refuses the same version as "previously staged": it has the package,
# and sending it again can't help, so that isn't a failure.
set -euo pipefail
[ $# -gt 0 ] || { echo "Usage: publish-npm.sh <package folder>..." >&2; exit 2; }

log=$(mktemp)
trap 'rm -f "$log"' EXIT
for folder in "$@"; do
  spec=$(node -p 'const p = require(require("path").resolve(process.argv[1], "package.json")); `${p.name}@${p.version}`' "$folder")
  if npm view "$spec" version >/dev/null 2>&1; then
    echo "::notice::$spec already published; skipping"
  elif (cd "$folder" && npm publish --access public --provenance) 2>&1 | tee "$log"; then
    :
  elif grep -q "Cannot publish over previously staged version" "$log"; then
    echo "::warning::npm has $spec but is still reviewing it, so it doesn't show it yet"
  else
    exit 1
  fi
done
