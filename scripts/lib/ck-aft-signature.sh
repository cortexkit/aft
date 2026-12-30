#!/usr/bin/env bash
# macOS signing, signature checks and the ONNX Runtime smoke for the
# supervised AFT module (ck-aft) and the published binaries. Staging and
# placement require a team signature. Published bytes additionally require
# CortexKit's Developer ID. A release build starts out signed ad hoc, with the
# identifier aft, until the release's signing job replaces that signature.
#
# The rule: identifier ck-aft, signed by a team identity (macOS permission
# grants given to the module, such as Files & Folders access for its own read
# and search tools, are recorded against identifier plus team, so neither may
# change between cards, and an ad-hoc card would be asked again after every
# rebuild), hardened runtime, no get-task-allow, and exactly one
# hardened-runtime exception, com.apple.security.cs.disable-library-validation.
# AFT needs it to load the ONNX Runtime library downloaded from Microsoft's
# releases, which is signed without a Team ID and would otherwise be refused.
#
# On macOS arm64 the module can also be an app folder, such as Agent Foundational Toolkit.app,
# with the program at Contents/MacOS/ck-aft. The same rule holds for it with one
# difference: its identifier is the app's. Its signature names the Info.plist and
# every other file in the folder, so the functions below take the folder and
# check it whole.
#
# The identity for a daemon staged on a developer's Mac (stage-card.sh) comes
# from CK_AFT_SIGN_IDENTITY, else the first valid "Apple Development:" identity
# in the login keychain. It is never committed.

CK_AFT_IDENTIFIER="ck-aft"
# The app's identifier in cortexkit/commons, .github/actions/macos-module-app/modules.json.
CK_AFT_APP_IDENTIFIER="io.cortexkit.code-tools"
# CortexKit's Apple developer team. It is public: every signature names it.
# shellcheck disable=SC2034 # The release signing script reads it too.
CK_AFT_TEAM="5R5846NBPW"
CK_AFT_ENTITLEMENTS="${CK_AFT_ENTITLEMENTS:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/ck-aft.entitlements.plist}"
CK_AFT_EXCEPTION="com.apple.security.cs.disable-library-validation"
# Overridable so the release scripts can be tested on Linux.
CK_AFT_PLIST_BUDDY="${CK_AFT_PLIST_BUDDY:-/usr/libexec/PlistBuddy}"

# Print what has to be checked as one piece for a module path: the app folder,
# when the path is one or leads to a program inside one, else the path itself.
# An installed app is started through a link, so links are followed.
ck_aft_whole() {
  python3 - "$1" <<'PY'
import os, sys
given = sys.argv[1]
real = os.path.realpath(given)
macos, contents = os.path.dirname(real), os.path.dirname(os.path.dirname(real))
app = os.path.dirname(contents)
if os.path.isdir(real):
    print(real)
elif os.path.basename(macos) == "MacOS" and os.path.basename(contents) == "Contents" and app.endswith(".app"):
    print(app)
else:
    print(given)
PY
}

# Print the program itself: the one inside an app folder, else the path.
ck_aft_program() {
  if [ -d "$1" ]; then
    printf '%s/Contents/MacOS/ck-aft\n' "$1"
  else
    printf '%s\n' "$1"
  fi
}

# Print the identifier that a module must be signed with.
ck_aft_expected_identifier() {
  if [ -d "$1" ]; then
    printf '%s\n' "$CK_AFT_APP_IDENTIFIER"
  else
    printf '%s\n' "$CK_AFT_IDENTIFIER"
  fi
}

# Resolve the team signing identity, or fail with the reason.
ck_aft_sign_identity() {
  if [ -n "${CK_AFT_SIGN_IDENTITY:-}" ]; then
    printf '%s\n' "$CK_AFT_SIGN_IDENTITY"
    return 0
  fi
  local found
  found="$(security find-identity -v -p codesigning 2>/dev/null |
    sed -n 's/^ *[0-9][0-9]*) [0-9A-F]\{40\} "\(Apple Development: [^"]*\)"$/\1/p' | head -1)"
  if [ -z "$found" ]; then
    echo "ck-aft signing: no Apple Development identity in the keychain; set CK_AFT_SIGN_IDENTITY" >&2
    return 1
  fi
  printf '%s\n' "$found"
}

# Every signature uses the same hardened runtime and entitlements.
# Usage: ck_aft_sign_binary <binary> <identity> <identifier> [codesign option]...
ck_aft_sign_binary() {
  local binary="$1" identity="$2" identifier="$3"
  shift 3
  codesign --force --sign "$identity" --identifier "$identifier" -o runtime \
    --entitlements "$CK_AFT_ENTITLEMENTS" "$@" "$binary"
}

# Sign daemon cards with their pinned identifier and team identity.
ck_aft_sign() {
  local identity
  identity="$(ck_aft_sign_identity)" || return 1
  ck_aft_sign_binary "$1" "$identity" "$CK_AFT_IDENTIFIER"
}

# A build machine has no team identity. Pin aft instead of codesign's
# content-derived ID. The identifier differs from the published ck-aft, so
# bytes that skipped the signing job can't pass the release check.
ck_aft_sign_build() {
  ck_aft_sign_binary "$1" - aft
}

# Sign the bytes that will be published. Notarization requires the secure
# timestamp, which also keeps the signature valid after the certificate expires.
# Usage: ck_aft_sign_release <binary> <Developer ID Application identity>
ck_aft_sign_release() {
  ck_aft_sign_binary "$1" "$2" "$CK_AFT_IDENTIFIER" --timestamp
}

# Read back the signed bytes, including all entitlements, before publication.
# <team> is "none" (ad hoc allowed), "any" (some team), or an exact team ID.
# Usage: ck_aft_check_binary_signature <binary-or-app> <error-prefix> <identifier> <team>
ck_aft_check_binary_signature() {
  local binary="$1" prefix="$2" identifier="$3" required_team="$4"
  local details entitlements_xml flags plist keys key team

  if ! codesign --verify --strict "$binary" 2>/dev/null; then
    echo "$prefix: signature invalid: codesign --verify --strict failed for $binary" >&2
    return 1
  fi
  details="$(codesign -dv "$binary" 2>&1)" || {
    echo "$prefix: signature unreadable: codesign -dv failed for $binary" >&2
    return 1
  }
  printf '%s\n' "$details" | sed 's/^/    /'

  if ! printf '%s\n' "$details" | grep -qx "Identifier=$identifier"; then
    echo "$prefix: signature identifier is not $identifier" >&2
    return 1
  fi
  # The later checks start this program, so it must be the one that was signed.
  if [ -d "$binary" ] && ! printf '%s\n' "$details" | grep -q '^Executable=.*/Contents/MacOS/ck-aft$'; then
    echo "$prefix: the app's program is not Contents/MacOS/ck-aft" >&2
    return 1
  fi
  team="$(printf '%s\n' "$details" | sed -n 's/^TeamIdentifier=//p')"
  if [ "$required_team" != none ] && { [ -z "$team" ] || [ "$team" = "not set" ]; }; then
    echo "$prefix: signed ad hoc (no TeamIdentifier): macOS would ask for the module's permissions again after every update" >&2
    return 1
  fi
  if [ "$required_team" != none ] && [ "$required_team" != any ] && [ "$team" != "$required_team" ]; then
    echo "$prefix: signed by team $team, expected $required_team" >&2
    return 1
  fi
  flags="$(printf '%s\n' "$details" | sed -n 's/^CodeDirectory .*flags=0x[0-9a-f]*(\([^)]*\)).*/\1/p')"
  case ",$flags," in
    *,runtime,*) ;;
    *)
      echo "$prefix: hardened runtime missing: CodeDirectory flags are ($flags), expected runtime" >&2
      return 1
      ;;
  esac

  entitlements_xml="$(codesign -d --entitlements - --xml "$binary" 2>/dev/null)"
  echo "    entitlements: ${entitlements_xml:-<none>}"
  plist="$(mktemp "${TMPDIR:-/tmp}/ck-aft-entitlements.XXXXXX")"
  printf '%s' "$entitlements_xml" > "$plist"
  # PlistBuddy, not plutil: the keys must be read literally, and plutil splits
  # a key on its dots as a key path.
  keys="$("$CK_AFT_PLIST_BUDDY" -c Print "$plist" 2>/dev/null | sed -n 's/^    \([^ ]*\) = .*/\1/p')"
  if "$CK_AFT_PLIST_BUDDY" -c "Print :com.apple.security.get-task-allow" "$plist" >/dev/null 2>&1; then
    rm -f "$plist"
    echo "$prefix: get-task-allow present: any same-user process could attach a debugger" >&2
    return 1
  fi
  if [ "$("$CK_AFT_PLIST_BUDDY" -c "Print :$CK_AFT_EXCEPTION" "$plist" 2>/dev/null)" != "true" ]; then
    rm -f "$plist"
    echo "$prefix: library validation not disabled: $CK_AFT_EXCEPTION is not true, so the ONNX Runtime load would fail" >&2
    return 1
  fi
  rm -f "$plist"
  for key in $keys; do
    if [ "$key" != "$CK_AFT_EXCEPTION" ]; then
      echo "$prefix: unexpected entitlement $key: the module carries only $CK_AFT_EXCEPTION" >&2
      return 1
    fi
  done
  echo "    signature ok: identifier $identifier, team $team, flags ($flags), exceptions: $CK_AFT_EXCEPTION"
}

# Daemon permissions are keyed to identifier plus team, so ad hoc is forbidden.
ck_aft_check_signature() {
  ck_aft_check_binary_signature "$1" "$2" "$(ck_aft_expected_identifier "$1")" any
}

# A build may be ad hoc, but never relaxes the runtime or entitlement checks.
ck_aft_check_build_signature() {
  ck_aft_check_binary_signature "$1" "$2" aft none
}

# The release workflow's trial runs also make an app without a certificate, signed
# ad hoc. Its identifier, runtime and entitlements must be those of a release.
ck_aft_check_rehearsal_app_signature() {
  ck_aft_check_binary_signature "$1" "$2" "$CK_AFT_APP_IDENTIFIER" none
}

# Published bytes: CortexKit's team is not enough, because its development
# certificates carry the same team and Gatekeeper refuses their downloads.
ck_aft_check_release_signature() {
  local binary="$1" prefix="$2" details
  ck_aft_check_binary_signature "$binary" "$prefix" "$(ck_aft_expected_identifier "$binary")" "$CK_AFT_TEAM" || return 1
  # Authorities and timestamps appear only at this verbosity.
  details="$(codesign -d --verbose=2 "$binary" 2>&1)" || {
    echo "$prefix: signature unreadable: codesign -d failed for $binary" >&2
    return 1
  }
  if ! printf '%s\n' "$details" | grep -q '^Authority=Developer ID Application: '; then
    echo "$prefix: not signed with a Developer ID Application certificate" >&2
    return 1
  fi
  if ! printf '%s\n' "$details" | grep -q '^Timestamp='; then
    echo "$prefix: signature has no secure timestamp" >&2
    return 1
  fi
}

# Debug symbols are found by the program's UUID, which signing must not change.
# Usage: ck_aft_check_dsym <binary-or-app> <aft.dSYM>
ck_aft_check_dsym() {
  local binary_uuid dsym_uuid
  binary_uuid="$(ck_aft_uuids "$(ck_aft_program "$1")")"
  dsym_uuid="$(ck_aft_uuids "$2")"
  if [ -z "$binary_uuid" ] || [ "$binary_uuid" != "$dsym_uuid" ]; then
    echo "::error::the dSYM doesn't match the signed program: program ${binary_uuid:-has no UUID}, dSYM ${dsym_uuid:-has no UUID}" >&2
    return 1
  fi
  echo "    dSYM matches the signed program: $binary_uuid"
}

ck_aft_uuids() {
  xcrun dwarfdump --uuid "$1" | awk '/^UUID:/ { print $2, $3 }' | sort
}

# The Intel app must be able to start without any separately installed libraries.
ck_aft_check_system_libraries() (
  set -o pipefail
  # Skip the first line (the executable's name), but require a library list.
  otool -L "$1" | awk '
    NR > 1 && $1 !~ /^\/(usr\/lib|System\/Library)\// {
      print "::error::unexpected linked library:" $0
      failed = 1
    }
    END { if (NR < 2) print "::error::no linked libraries reported"; exit (NR < 2 || failed) }
  '
)

# Keep the first cleanup failure fatal even if a retry can remove the directory.
# A process still using the smoke workspace after warmup must not go unnoticed.
ck_aft_cleanup_onnx_smoke() {
  local work="$1" prefix="$2" holders
  if rm -rf "$work"; then
    return 0
  fi

  echo "$prefix: ONNX Runtime smoke cleanup failed for $work; checking for leftover files and processes" >&2
  sleep 1
  ls -laR "$work" >&2 || :
  if command -v lsof >/dev/null 2>&1; then
    # lsof can return nonzero even when it reports some open files.
    holders="$(lsof +c 0 +D "$work")" || :
    if [ -n "$holders" ]; then
      echo "$prefix: processes still holding the ONNX Runtime smoke workspace (command and PID):" >&2
      printf '%s\n' "$holders" >&2
    else
      echo "$prefix: lsof reported no holders for $work" >&2
    fi
  else
    echo "$prefix: lsof unavailable; cannot identify processes holding $work" >&2
  fi

  if rm -rf "$work"; then
    echo "$prefix: ONNX Runtime smoke workspace removed on retry; initial cleanup failure still fails the smoke" >&2
  else
    echo "$prefix: ONNX Runtime smoke workspace still could not be removed: $work" >&2
  fi
  return 1
}

# Verify the library-validation exception with a real ONNX Runtime load.
# A flags-only check would pass a binary whose semantic search is dead.
# Runs `warmup --only semantic` on a one-file project with an isolated HOME and
# storage, pointing ORT_DYLIB_PATH at an installed runtime.
# Usage: ck_aft_smoke_onnx <binary-or-app> <error-prefix>
ck_aft_smoke_onnx() {
  local binary="$1" prefix="$2"
  local ort="${CK_SMOKE_ORT_DYLIB:-$HOME/.local/share/cortexkit/aft/onnxruntime/1.24.4/libonnxruntime.dylib}"
  local models="${CK_SMOKE_MODEL_CACHE:-$HOME/.local/share/cortexkit/aft/semantic/models}"
  local work output status failed=0

  if [ ! -f "$ort" ]; then
    echo "$prefix: ONNX Runtime smoke cannot run: no runtime at $ort (set CK_SMOKE_ORT_DYLIB)" >&2
    return 1
  fi
  if [ ! -d "$models/models--Qdrant--all-MiniLM-L6-v2-onnx" ]; then
    echo "$prefix: ONNX Runtime smoke cannot run: no MiniLM model cache in $models (set CK_SMOKE_MODEL_CACHE)" >&2
    return 1
  fi
  work="$(mktemp -d "${TMPDIR:-/tmp}/ck-aft-smoke.XXXXXX")"
  mkdir -p "$work/home" "$work/storage/semantic" "$work/root"
  # Keep the template interpolation literal in the TypeScript fixture.
  # shellcheck disable=SC2016
  printf 'export function greetUser(name: string) {\n  return `hello ${name}`;\n}\n' > "$work/root/app.ts"
  # A copy, so the smoke never writes into the operator's model cache; `-c`
  # clones on APFS and costs no space.
  cp -Rc "$models" "$work/storage/semantic/models" 2>/dev/null || cp -R "$models" "$work/storage/semantic/models"
  # Keep test-launched executables visibly separate from fleet daemons in
  # Activity Monitor, even when the signed candidate itself is named ck-aft.
  if [ -d "$binary" ]; then
    # macOS kills a copy of an app's program that lacks the app around it. The
    # link stands for the one through which an installed app is started.
    cp -R "$binary" "$work/ckdev-aft.app"
    ln -s "$(ck_aft_program "$work/ckdev-aft.app")" "$work/ckdev-aft"
  else
    cp "$binary" "$work/ckdev-aft"
    chmod 755 "$work/ckdev-aft"
  fi

  status=0
  output="$(env -i PATH=/usr/bin:/bin HOME="$work/home" AFT_STORAGE_DIR="$work/storage" \
    ORT_DYLIB_PATH="$ort" "$work/ckdev-aft" warmup --root "$work/root" --only semantic --timeout 120000 2>&1)" || status=$?
  ck_aft_cleanup_onnx_smoke "$work" "$prefix" || failed=1
  if [ "$status" -ne 0 ] || ! printf '%s\n' "$output" | grep -q '^aft warmup: semantic_index ready$'; then
    echo "$prefix: ONNX Runtime smoke failed: the signed binary could not load $ort (exit $status)" >&2
    failed=1
  fi
  if [ "$failed" -ne 0 ]; then
    printf '%s\n' "$output" | sed 's/^/    /' >&2
    return 1
  fi
  echo "    smoke: exercised $CK_AFT_EXCEPTION: loaded ONNX Runtime $ort (sha256 $(shasum -a 256 "$ort" | awk '{print $1}')) and built a semantic index"
}
