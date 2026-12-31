#!/usr/bin/env bash
# Install pinned TypeScript servers for the real-server Rust tests. The
# installs have their own manifests and do not use repository dependencies:
#   <dir>/ts7/node_modules  typescript 7 and its platform package, served by
#                           the native language server (tsc --lsp --stdio)
#   <dir>/ts5/node_modules  typescript 5 and typescript-language-server
#   <dir>/ts4/node_modules  typescript 4.9, served by the language server in ts5
# CI exports these paths through $GITHUB_ENV. To run locally, set
# AFT_TEST_TS7_NODE_MODULES, AFT_TEST_TS5_NODE_MODULES, and
# AFT_TEST_TS4_NODE_MODULES to the corresponding paths printed below. The
# tests report skips when the paths are unset. CI verifies the versions before
# exporting any paths, including when it restores installs from the cache.
#
# Changing a version here changes this file's hash, which is the cache key.
set -euo pipefail

TS7_VERSION="7.0.2"
TS5_VERSION="5.9.3"
TS4_VERSION="4.9.5"
TSLS_VERSION="6.0.1"

dest="${1:?usage: install-typescript-test-servers.sh <dir>}"
mkdir -p "$dest"
dest="$(cd "$dest" && pwd)"

installed_version() {
  local package_json="$1"
  [ -f "$package_json" ] || return 0
  sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' "$package_json" | head -n 1
}

install_into() {
  local dir="$1"
  shift
  rm -rf "$dir"
  mkdir -p "$dir"
  printf '{"name":"%s","private":true}\n' "$(basename "$dir")" >"$dir/package.json"
  (cd "$dir" && npm install --save-exact --save-dev --ignore-scripts --no-audit --no-fund "$@")
}

check_program_version() {
  local program="$1" expected="$2" actual
  if ! actual="$("$program" --version)" || [ "$actual" != "$expected" ]; then
    printf 'Expected %s to report %s, got %s\n' "$program" "$expected" "${actual:-no version}" >&2
    exit 1
  fi
}

ts7="$dest/ts7"
if [ "$(installed_version "$ts7/node_modules/typescript/package.json")" != "$TS7_VERSION" ] ||
  ! ls "$ts7"/node_modules/@typescript/typescript-*/lib/tsc* >/dev/null 2>&1; then
  install_into "$ts7" "typescript@$TS7_VERSION"
fi
ls "$ts7"/node_modules/@typescript/typescript-*/lib/tsc* >/dev/null 2>&1 || {
  echo "typescript@$TS7_VERSION installed without its platform package in $ts7" >&2
  exit 1
}

ts5="$dest/ts5"
if [ "$(installed_version "$ts5/node_modules/typescript/package.json")" != "$TS5_VERSION" ] ||
  [ "$(installed_version "$ts5/node_modules/typescript-language-server/package.json")" != "$TSLS_VERSION" ]; then
  install_into "$ts5" "typescript@$TS5_VERSION" "typescript-language-server@$TSLS_VERSION"
fi
[ -f "$ts5/node_modules/typescript/lib/tsserver.js" ] || {
  echo "typescript@$TS5_VERSION in $ts5 has no lib/tsserver.js" >&2
  exit 1
}

ts4="$dest/ts4"
if [ "$(installed_version "$ts4/node_modules/typescript/package.json")" != "$TS4_VERSION" ] ||
  [ ! -f "$ts4/node_modules/typescript/lib/tsserver.js" ]; then
  install_into "$ts4" "typescript@$TS4_VERSION"
fi
[ "$(installed_version "$ts4/node_modules/typescript/package.json")" = "$TS4_VERSION" ] &&
  [ -f "$ts4/node_modules/typescript/lib/tsserver.js" ] || {
  echo "typescript@$TS4_VERSION in $ts4 is missing or has no lib/tsserver.js" >&2
  exit 1
}

check_program_version "$ts7/node_modules/.bin/tsc" "Version $TS7_VERSION"
check_program_version "$ts5/node_modules/.bin/tsc" "Version $TS5_VERSION"
check_program_version "$ts5/node_modules/.bin/typescript-language-server" "$TSLS_VERSION"
check_program_version "$ts4/node_modules/.bin/tsc" "Version $TS4_VERSION"

echo "TypeScript $TS7_VERSION: $ts7/node_modules"
echo "TypeScript $TS5_VERSION + typescript-language-server $TSLS_VERSION: $ts5/node_modules"
echo "TypeScript $TS4_VERSION: $ts4/node_modules (served by typescript-language-server in ts5)"
if [ -n "${GITHUB_ENV:-}" ]; then
  {
    echo "AFT_TEST_TS7_NODE_MODULES=$ts7/node_modules"
    echo "AFT_TEST_TS5_NODE_MODULES=$ts5/node_modules"
    echo "AFT_TEST_TS4_NODE_MODULES=$ts4/node_modules"
  } >>"$GITHUB_ENV"
fi
