#!/usr/bin/env bash
# Turn a macOS build bundle into the bytes AFT publishes: sign the program with
# CortexKit's Developer ID, have Apple notarize it, and write a new bundle that
# keeps the build's own provenance. The new bundle appears only after Apple
# accepted the program, so a refused one can't reach a later job.
#
# Usage: release-sign-macos.sh <rust-target> <build-bundle> <signed-bundle>
set -euo pipefail

target="${1:?usage: $0 <rust-target> <build-bundle> <signed-bundle>}"
bundle="${2:?build bundle is required}"
signed_bundle="${3:?signed bundle path is required}"
case "$target" in
  aarch64-apple-darwin|x86_64-apple-darwin) ;;
  *) echo "release signing: not a macOS target: $target" >&2; exit 2 ;;
esac
: "${APP_STORE_CONNECT_API_KEY_PATH:?App Store Connect API key path is required}"
: "${APP_STORE_CONNECT_API_KEY_ID:?App Store Connect API key ID is required}"
: "${APP_STORE_CONNECT_API_ISSUER_ID:?App Store Connect API issuer ID is required}"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=lib/ck-aft-signature.sh
source "$root/scripts/lib/ck-aft-signature.sh"
work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/aft-sign.XXXXXX")"
trap 'rm -rf "$work"' EXIT
binary="$work/ck-aft"

# Refuse a bundle from another commit, target or build before signing it: the
# signature vouches for whatever it is put on.
python3 "$root/scripts/native-release-artifact.py" unpack-published \
  --target "$target" --archive "$bundle" --binary "$binary" --dsym "$work/dsym.zip"

# An Apple Development certificate of the same team also signs, but Apple won't
# notarize the result, so accept only one unambiguous Developer ID identity.
identities="$(security find-identity -v -p codesigning)"
identity="$(printf '%s\n' "$identities" |
  sed -n "s/.*\"\\(Developer ID Application: .* ($CK_AFT_TEAM)\\)\".*/\\1/p" | sort -u)"
if [ -z "$identity" ] || [ "$(printf '%s\n' "$identity" | wc -l)" -ne 1 ]; then
  echo "::error::release signing needs exactly one valid Developer ID Application identity of team $CK_AFT_TEAM" >&2
  exit 1
fi
ck_aft_sign_release "$binary" "$identity"
ck_aft_check_release_signature "$binary" release-sign

# Debug symbols are found by the program's UUID, which signing must not change.
uuids() {
  xcrun dwarfdump --uuid "$1" | awk '/^UUID:/ { print $2, $3 }' | sort
}
ditto -x -k "$work/dsym.zip" "$work/dsym"
binary_uuid="$(uuids "$binary")"
dsym_uuid="$(uuids "$work/dsym/aft.dSYM")"
if [ -z "$binary_uuid" ] || [ "$binary_uuid" != "$dsym_uuid" ]; then
  echo "::error::the dSYM doesn't match the signed program: program ${binary_uuid:-has no UUID}, dSYM ${dsym_uuid:-has no UUID}" >&2
  exit 1
fi
echo "    dSYM matches the signed program: $binary_uuid"

# Apple accepts a ZIP, not a bare program. This ZIP is only for the submission.
ditto -c -k "$binary" "$work/ck-aft.zip"
credentials=(--key "$APP_STORE_CONNECT_API_KEY_PATH" --key-id "$APP_STORE_CONNECT_API_KEY_ID"
  --issuer "$APP_STORE_CONNECT_API_ISSUER_ID")
submit_status=0
result="$(xcrun notarytool submit "$work/ck-aft.zip" "${credentials[@]}" \
  --wait --timeout 30m --output-format json)" || submit_status=$?
printf '%s\n' "$result"
# notarytool can exit 0 for a refused program, so the verdict is in the reply.
field() {
  printf '%s\n' "$result" | python3 -c 'import json, sys
try:
    print(json.load(sys.stdin).get(sys.argv[1], ""))
except (ValueError, AttributeError):
    pass' "$1"
}
verdict="$(field status)"
if [ "$submit_status" -ne 0 ] || [ "$verdict" != Accepted ]; then
  submission="$(field id)"
  echo "::error::Apple did not accept the notarization of $target within 30 minutes: status ${verdict:-unknown}, notarytool exit $submit_status" >&2
  if [ -n "$submission" ]; then
    echo "Apple's log for submission $submission:"
    xcrun notarytool log "$submission" "${credentials[@]}" ||
      echo "Apple has no log for this submission yet" >&2
  fi
  exit 1
fi
# A ticket can't be stapled to a bare program or a ZIP. Gatekeeper looks it up
# online on the first start instead.

python3 "$root/scripts/native-release-artifact.py" pack-signed \
  --target "$target" --archive "$bundle" --binary "$binary" --output "$signed_bundle"
