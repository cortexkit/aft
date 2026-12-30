#!/usr/bin/env bash
# The parts of making the macOS app that are AFT's own. The app itself is made
# by CortexKit's shared step (.github/actions/macos-app).
#
# program: take the program out of a macOS build's bundle, under the name that
#   it has in the app, and tell the workflow the app's version.
# check: check a finished ZIP against the bundle whose program it was made from.
#   The app must be signed as AFT's own scripts demand, its program must match
#   the build's debug symbols, and it must be able to load a grammar. "release"
#   asks for CortexKit's Developer ID. "ad-hoc" is for a rehearsal without one.
#   On Intel, also check that the program starts with only macOS libraries linked.
#
# Usage: release-macos-app.sh program <target> <bundle> <folder>
#        release-macos-app.sh check <target> <zip> <bundle> release|ad-hoc
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=lib/ck-aft-signature.sh
source "$root/scripts/lib/ck-aft-signature.sh"
# shellcheck source=lib/ck-aft-grammar-smoke.sh
source "$root/scripts/lib/ck-aft-grammar-smoke.sh"

usage() {
  sed -n 's/^# \(Usage: .*\)/\1/p; s/^#  \( *release-macos-app.sh check .*\)/ \1/p' "$0" >&2
  exit 2
}

unpack_program() {
  python3 "$root/scripts/native-release-artifact.py" unpack-published \
    --target "$1" --archive "$2" --binary "$3/ck-aft" --dsym "$3/dsym.zip"
}

write_program() {
  local target="$1" bundle="$2" folder="$3" version
  unpack_program "$target" "$bundle" "$folder"
  # A tag promises a version. A rehearsal has none and takes the program's own.
  if [ "${GITHUB_EVENT_NAME:-}" = push ]; then
    version="${GITHUB_REF_NAME#v}"
  else
    version="$("$folder/ck-aft" --version)"
    version="${version#aft }"
  fi
  echo "The app gets version $version"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    printf 'program=%s\nversion=%s\n' "$folder/ck-aft" "$version" >> "$GITHUB_OUTPUT"
  fi
}

check_app() {
  local target="$1" archive="$2" bundle="$3" signer="$4" apps program
  # Not local: the trap runs after this function has returned.
  work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/aft-app-check.XXXXXX")"
  trap 'rm -rf "$work"' EXIT
  unpack_program "$target" "$bundle" "$work"
  ditto -x -k "$work/dsym.zip" "$work/dsym"
  ditto -x -k "$archive" "$work/unpacked"
  apps=("$work/unpacked"/*.app)
  if [ "${#apps[@]}" -ne 1 ] || [ ! -d "${apps[0]}" ]; then
    echo "::error::$archive must hold exactly one app" >&2
    return 1
  fi
  case "$signer" in
    release) ck_aft_check_release_signature "${apps[0]}" release-app ;;
    ad-hoc) ck_aft_check_rehearsal_app_signature "${apps[0]}" release-app ;;
  esac
  ck_aft_check_dsym "${apps[0]}" "$work/dsym/aft.dSYM"
  program="$(ck_aft_program "${apps[0]}")"
  if [ "$target" = x86_64-apple-darwin ]; then
    ck_aft_check_system_libraries "$program"
    "$program" --version
  fi
  ck_aft_smoke_grammar "$program" release-app
}

case "${1:-}:$#:${5:-}" in
  program:4:) write_program "$2" "$3" "$4" ;;
  check:5:release | check:5:ad-hoc) check_app "$2" "$3" "$4" "$5" ;;
  *) usage ;;
esac
