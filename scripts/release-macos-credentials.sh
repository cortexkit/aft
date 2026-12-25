#!/usr/bin/env bash
# Put the release's Apple credentials on a macOS CI machine, or take them off.
# "import" reads the secrets from its environment and never prints them. The
# machine must be a GitHub-hosted one, which is discarded after the job.
#
# Usage: release-macos-credentials.sh import|remove   (needs RUNNER_TEMP)
set -euo pipefail

: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
certificate="$RUNNER_TEMP/developer-id.p12"
keychain="$RUNNER_TEMP/developer-id.keychain-db"
# scripts/release-sign-macos.sh gets this path from the workflow.
notary_key="$RUNNER_TEMP/notary-key.p8"

import_credentials() {
  local name missing=() password
  for name in DEVELOPER_ID_APPLICATION_CERTIFICATE_BASE64 DEVELOPER_ID_APPLICATION_CERTIFICATE_PASSWORD \
    APP_STORE_CONNECT_API_KEY APP_STORE_CONNECT_API_KEY_ID APP_STORE_CONNECT_API_ISSUER_ID; do
    [ -n "${!name:-}" ] || missing+=("$name")
  done
  if [ "${#missing[@]}" -gt 0 ]; then
    echo "::error::macOS release bytes can't be signed: this repository has no secret ${missing[*]}. Nothing unsigned is published; add the secrets, or build AFT from source instead." >&2
    return 1
  fi

  umask 077
  printf '%s' "$APP_STORE_CONNECT_API_KEY" > "$notary_key"
  CERTIFICATE_PATH="$certificate" python3 -c 'import base64, os
with open(os.environ["CERTIFICATE_PATH"], "wb") as out:
    out.write(base64.b64decode(os.environ["DEVELOPER_ID_APPLICATION_CERTIFICATE_BASE64"]))'

  password="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
  security create-keychain -p "$password" "$keychain"
  # Lock again after two hours, which is longer than the job may run.
  security set-keychain-settings -lut 7200 "$keychain"
  security unlock-keychain -p "$password" "$keychain"
  security import "$certificate" -k "$keychain" -P "$DEVELOPER_ID_APPLICATION_CERTIFICATE_PASSWORD" -A
  rm -f "$certificate"
  # Search only this keychain, so no other identity can be picked by accident.
  security list-keychains -d user -s "$keychain"
  # Without this, codesign would open a password dialog that nobody can answer.
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
}

remove_credentials() {
  rm -f "$certificate" "$notary_key"
  if [ -f "$keychain" ]; then
    security delete-keychain "$keychain"
  fi
}

case "${1:-}" in
  import) import_credentials ;;
  remove) remove_credentials ;;
  *) echo "usage: $0 import|remove" >&2; exit 2 ;;
esac
