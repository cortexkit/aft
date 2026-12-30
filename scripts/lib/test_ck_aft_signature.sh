#!/usr/bin/env bash
# Native macOS regression checks using real Mach-O signatures, not mocked flags.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=ck-aft-signature.sh
source "$ROOT/scripts/lib/ck-aft-signature.sh"
mkdir -p "$ROOT/target/scratch"
work="$(mktemp -d "$ROOT/target/scratch/signature-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
export TMPDIR="$work"
printf 'int main(void) { return 0; }\n' > "$work/main.c"
clang "$work/main.c" -o "$work/original"
passed=0

accept() {
  local name="$1"
  shift
  if ! "$@" > "$work/check.log" 2>&1; then
    cat "$work/check.log" >&2
    echo "FAIL: $name" >&2
    exit 1
  fi
  passed=$((passed + 1))
  echo "PASS: $name"
}

reject() {
  local name="$1" reason="$2"
  shift 2
  if "$@" > "$work/check.log" 2>&1; then
    echo "FAIL: $name was accepted" >&2
    exit 1
  fi
  if ! grep -qF "$reason" "$work/check.log"; then
    cat "$work/check.log" >&2
    echo "FAIL: $name did not report $reason" >&2
    exit 1
  fi
  passed=$((passed + 1))
  echo "PASS: $name"
}

cp "$work/original" "$work/aft"
ck_aft_sign_build "$work/aft"
accept 'hardened ad-hoc build signature' ck_aft_check_build_signature "$work/aft" test
accept 'signed build executable starts' "$work/aft"
reject 'daemon rejects the build identifier' 'signature identifier is not ck-aft' ck_aft_check_signature "$work/aft" test
reject 'release rejects the build signature' 'signature identifier is not ck-aft' ck_aft_check_release_signature "$work/aft" test

# Keep the daemon entry point team-only, even if an operator chooses ad hoc.
CK_AFT_SIGN_IDENTITY=- ck_aft_sign "$work/aft"
reject 'daemon rejects ad hoc with ck-aft identifier' 'signed ad hoc (no TeamIdentifier)' ck_aft_check_signature "$work/aft" test
reject 'release rejects ad hoc with ck-aft identifier' 'signed ad hoc (no TeamIdentifier)' ck_aft_check_release_signature "$work/aft" test

# A valid ad-hoc signature with identifier aft but no runtime option must fail
# the runtime check, rather than failing because of an identifier mismatch.
cp "$work/original" "$work/aft"
codesign --force --sign - --identifier aft "$work/aft"
reject 'signing without the runtime option' 'hardened runtime missing' ck_aft_check_build_signature "$work/aft" test

for value in true false; do
  cp "$CK_AFT_ENTITLEMENTS" "$work/debug.plist"
  /usr/libexec/PlistBuddy -c "Add :com.apple.security.get-task-allow bool $value" "$work/debug.plist"
  CK_AFT_ENTITLEMENTS="$work/debug.plist" ck_aft_sign_build "$work/aft"
  reject "get-task-allow=$value is forbidden" 'get-task-allow present' ck_aft_check_build_signature "$work/aft" test
done

cp "$CK_AFT_ENTITLEMENTS" "$work/extra.plist"
/usr/libexec/PlistBuddy -c 'Add :com.apple.security.cs.allow-jit bool true' "$work/extra.plist"
CK_AFT_ENTITLEMENTS="$work/extra.plist" ck_aft_sign_build "$work/aft"
reject 'extra runtime exception is forbidden' 'unexpected entitlement' ck_aft_check_build_signature "$work/aft" test

cp "$CK_AFT_ENTITLEMENTS" "$work/disabled.plist"
/usr/libexec/PlistBuddy -c "Set :$CK_AFT_EXCEPTION false" "$work/disabled.plist"
CK_AFT_ENTITLEMENTS="$work/disabled.plist" ck_aft_sign_build "$work/aft"
reject 'library validation exception must be true' 'library validation not disabled' ck_aft_check_build_signature "$work/aft" test

ck_aft_sign_binary "$work/aft" - wrong
reject 'build identifier must be aft' 'signature identifier is not aft' ck_aft_check_build_signature "$work/aft" test
codesign --remove-signature "$work/aft"
reject 'unsigned binary is forbidden' 'signature invalid' ck_aft_check_build_signature "$work/aft" test

# An app folder is signed and checked whole, under its own identifier.
app="$work/Agent Foundational Toolkit.app"
new_app() {
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  cp "$app_program" "$app/Contents/MacOS/${1:-ck-aft}"
  echo notices > "$app/Contents/Resources/THIRD-PARTY-NOTICES.md"
  /usr/libexec/PlistBuddy -c "Add :CFBundleExecutable string ${1:-ck-aft}" -c 'Add :CFBundlePackageType string APPL' \
    -c "Add :CFBundleIdentifier string ${2:-$CK_AFT_APP_IDENTIFIER}" "$app/Contents/Info.plist" >/dev/null
  codesign --force --sign - -o runtime --entitlements "$CK_AFT_ENTITLEMENTS" "$app" 2>/dev/null
}

mkdir -p "$work/bin"
native_arch="$(uname -m)"
for arch in arm64 x86_64; do
  app_program="$work/program-$arch"
  clang -arch "$arch" "$work/main.c" -framework CoreFoundation -o "$app_program"
  new_app
  accept "$arch ad-hoc app of a rehearsal" ck_aft_check_rehearsal_app_signature "$app" test
  # Checking the other architecture's signature does not require emulation.
  if [ "$arch" = "$native_arch" ]; then
    accept "$arch signed app starts" "$app/Contents/MacOS/ck-aft"
  fi
  accept "$arch app links only macOS libraries" ck_aft_check_system_libraries "$app/Contents/MacOS/ck-aft"
  reject "$arch release rejects an ad-hoc app" 'signed ad hoc (no TeamIdentifier)' ck_aft_check_release_signature "$app" test
  reject "$arch daemon rejects an ad-hoc app" 'signed ad hoc (no TeamIdentifier)' ck_aft_check_signature "$app" test
  ln -sf "$app/Contents/MacOS/ck-aft" "$work/bin/ck-aft"
  for placed in "$app" "$work/bin/ck-aft"; do
    reject "$arch placed app is checked as an app: ${placed##*/}" 'signed ad hoc (no TeamIdentifier)' bash "$ROOT/scripts/verify-placed-card.sh" "$placed"
  done
  echo changed > "$app/Contents/Resources/THIRD-PARTY-NOTICES.md"
  reject "$arch changed file in the app" 'signature invalid' ck_aft_check_rehearsal_app_signature "$app" test
  new_app
  touch "$app/Contents/Resources/extra"
  reject "$arch file added to the app" 'signature invalid' ck_aft_check_rehearsal_app_signature "$app" test
  new_app ck-aft ck-aft
  reject "$arch app with the bare program identifier" "signature identifier is not $CK_AFT_APP_IDENTIFIER" ck_aft_check_rehearsal_app_signature "$app" test
  new_app other
  reject "$arch app with another program" "the app's program is not Contents/MacOS/ck-aft" ck_aft_check_rehearsal_app_signature "$app" test
  CK_AFT_ENTITLEMENTS="$work/extra.plist" new_app
  reject "$arch app with an extra entitlement" 'unexpected entitlement' ck_aft_check_rehearsal_app_signature "$app" test
done

printf 'int extra(void) { return 0; }\n' > "$work/extra.c"
printf 'int extra(void); int main(void) { return extra(); }\n' > "$work/link-extra.c"
clang -arch x86_64 -dynamiclib -install_name @rpath/libextra.dylib "$work/extra.c" -o "$work/libextra.dylib"
clang -arch x86_64 "$work/link-extra.c" "$work/libextra.dylib" -o "$work/linked-extra"
reject 'Intel program links a non-system library' 'unexpected linked library:' ck_aft_check_system_libraries "$work/linked-extra"
echo "signature tests: $passed passed"
