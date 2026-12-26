#!/usr/bin/env bash
# Cut a daemon placement card for SUBC from the current checkout.
#
# A "card" is the release binary staged for the daemon supervisor's
# verify-then-place seam: it never touches the live deploy path (which
# would destroy the rollback image). The placer verifies the sidecar with
# `shasum -c`, so the sidecar is the exact `<hash>  <basename>` line over
# the SIGNED bytes, and the card's name carries the same hash so a stale
# sidecar can never be matched to a fresh card by a glob readback.
#
# On macOS the card is signed here, once, with a team identity (see
# scripts/lib/ck-aft-signature.sh), the pinned identifier ck-aft,
# hardened runtime and scripts/ck-aft.entitlements.plist (only
# com.apple.security.cs.disable-library-validation; never get-task-allow).
# The signature is read back from the card and the card is refused unless it
# matches, and the signed card must actually load ONNX Runtime (the code path
# the exception exists for) before it is staged. --skip-build cards cut from
# a release download go through the same signing and checks.
#
# Before the card is staged, it must be able to read the live storage root:
# scripts/lib/storage-floor-check.sh asks the card for its on-disk formats
# (`aft --formats`) and refuses it when any store is below the root's reader
# floor (<storage root>/reader-floor.json), when the card cannot report its
# formats, or when the floor cannot be read. This holds for --skip-build cards
# too, so a rollback image goes through the same gate. CK_AFT_STORAGE_DIR
# names the storage root when it is not the default one.
#
# Placement never re-signs: re-signing would drop hardened runtime or the
# entitlement unless repeated exactly, and would change the bytes the sidecar
# vouches for. Manual placement is a plain copy of the staged card, then a
# check of the file actually placed:
#   rm -f "$DEPLOY" && cp "$STAGING/$CARD" "$DEPLOY"
#   scripts/verify-placed-card.sh "$DEPLOY"
#
# Before building, the card's source must carry every change of the running
# card's source (scripts/lib/card-source-gate.sh); STAGE_ACK_MISSING lists the
# commits a card leaves out on purpose.
#
# Usage: scripts/stage-card.sh [--skip-build] [--keep-current] [discriminator ...]
#        scripts/stage-card.sh --app=<folder>
#   --app          stage a finished, signed app folder, such as the one in a
#                  release's ck-aft-darwin-arm64.zip, after checking its
#                  signature, the ONNX Runtime and grammar loads, the debug
#                  symbols and the storage floor. Unpack the dSYM of the same
#                  release to target/release/aft.dSYM first. The app goes into
#                  a folder of its own, with its checksum and format versions
#                  beside it, as the service takes it from CortexKit core
#                  0.25.37 on. ck-aft.current names single files only, so it
#                  stays as it is.
#   --keep-current stage the card and its sidecars but leave ck-aft.current
#                  naming the card it names now. Use it while a placement
#                  window is armed for another card: the placer refuses a
#                  card that ck-aft.current does not name, so moving it would
#                  make the armed window refuse (and roll back). Point
#                  ck-aft.current at this card by hand once the window is done.
#   discriminator  a string that must be present in the new card and
#                  absent from the running daemon image; each one is
#                  reported both ways so a stale build is refused here
#                  rather than after placement.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CALLER_DIR="$PWD"
cd "$REPO_ROOT"
# shellcheck source=lib/ck-aft-signature.sh
source "$REPO_ROOT/scripts/lib/ck-aft-signature.sh"
# shellcheck source=lib/ck-aft-grammar-smoke.sh
source "$REPO_ROOT/scripts/lib/ck-aft-grammar-smoke.sh"
# shellcheck source=lib/storage-floor-check.sh
source "$REPO_ROOT/scripts/lib/storage-floor-check.sh"
# shellcheck source=lib/card-source-gate.sh
source "$REPO_ROOT/scripts/lib/card-source-gate.sh"
# shellcheck source=lib/card-declaration.sh
source "$REPO_ROOT/scripts/lib/card-declaration.sh"

STAGING="${CK_STAGING_DIR:-$HOME/.local/share/cortexkit/staging}"
DEPLOY="${CK_DEPLOY_PATH:-$HOME/.local/share/cortexkit/bin/ck-aft}"
SKIP_BUILD=0
KEEP_CURRENT=0
APP=""
DISCRIMINATORS=()
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    --keep-current) KEEP_CURRENT=1 ;;
    --app=*) APP="${arg#--app=}" ;;
    -h|--help) sed -n '2,/^set /p' "$0" | sed 's/^# \{0,1\}//' | head -n -1; exit 0 ;;
    *) DISCRIMINATORS+=("$arg") ;;
  esac
done

# Refuse a card whose dSYM is another build's or has no debug info. Sets
# DSYM_UUID. Usage: check_dsym <program> <dSYM>
check_dsym() {
  IMAGE_UUID="$(dwarfdump --uuid "$1" | awk 'NR == 1 { gsub(/-/, "", $2); print toupper($2) }')"
  DSYM_UUID="$(dwarfdump --uuid "$2" | awk 'NR == 1 { gsub(/-/, "", $2); print toupper($2) }')"
  if [ -z "$IMAGE_UUID" ] || [ -z "$DSYM_UUID" ] || [ "$IMAGE_UUID" != "$DSYM_UUID" ]; then
    echo "stage-card: dSYM mismatch: card UUID ${IMAGE_UUID:-missing}, dSYM UUID ${DSYM_UUID:-missing}" >&2
    return 1
  fi
  # A matching UUID does not prove the bundle carries DWARF. Symbolicate the
  # executable's entry point (LC_MAIN) through it: a bundle with debug info
  # names it `main`, an empty one echoes the raw address back.
  DSYM_DWARF="$(find "$2/Contents/Resources/DWARF" -type f | head -1)"
  ENTRY_OFF="$(otool -l "$1" | awk '/LC_MAIN/ { found = 1 } found && /entryoff/ { print $2; exit }')"
  if [ -z "$DSYM_DWARF" ] || [ -z "$ENTRY_OFF" ] ||
    ! atos -o "$DSYM_DWARF" -arch arm64 "$(printf '0x%x' $((0x100000000 + ENTRY_OFF)))" 2>/dev/null |
    grep -q '^main '; then
    echo "stage-card: dSYM $2 has no usable debug info (the entry point does not symbolicate)" >&2
    return 1
  fi
}

# Check a finished app and stage a copy. Its signature seals the whole folder,
# so unlike a bare card it is never signed or changed here.
stage_app() {
  local app program revision name hash folder
  app="$(cd "$CALLER_DIR" && ck_aft_whole "$1")"
  program="$(ck_aft_program "$app")"
  if [ "$(uname -s)" != Darwin ] || [ ! -d "$app" ] || [ ! -f "$program" ]; then
    echo "stage-card: --app needs a Mac and an app folder with Contents/MacOS/ck-aft: $1" >&2
    return 1
  fi
  ck_aft_check_signature "$app" stage-card || return 1
  echo "==> smoke: ONNX Runtime load under the signed app"
  ck_aft_smoke_onnx "$app" stage-card || return 1
  ck_aft_smoke_grammar "$program" stage-card || return 1
  check_dsym "$program" "$REPO_ROOT/target/release/aft.dSYM" || return 1
  echo "    dSYM: matches the app's program (UUID $DSYM_UUID)"
  ck_aft_check_storage_floor "$program" "$(ck_aft_default_storage_root)" || return 1
  revision="$(ck_aft_card_revision "$program")"
  name="$(basename "$app")"
  hash="$(shasum -a 256 "$program" | awk '{ print $1 }')"
  folder="$STAGING/ck-aft-app.${hash:0:16}"
  rm -rf "$folder"
  mkdir -p "$folder"
  # ditto keeps the modes and the links, which the signature covers.
  ditto "$app" "$folder/$name"
  ck_aft_write_format_versions "$folder" ck-aft "$program" || return 1
  # The checksum names the program alone. The signature covers the rest, so
  # check it once more on the copy.
  (cd "$folder" && shasum -a 256 "$name/Contents/MacOS/ck-aft" > "$name.sha256" && shasum -c "$name.sha256" > /dev/null) || return 1
  ck_aft_check_signature "$folder/$name" stage-card || return 1
  echo "==> app: $folder/$name"
  echo "    sha256 of its program: $hash"
  echo "    self-report: $("$program" --version 2>/dev/null | head -1) (source ${revision:-unknown})"
  echo "==> hand SUBC: --staged \"$folder/$name\""
}

if [ -n "$APP" ]; then
  if [ "$SKIP_BUILD" -eq 1 ] || [ "$KEEP_CURRENT" -eq 1 ] || [ "${#DISCRIMINATORS[@]}" -gt 0 ]; then
    echo "stage-card: --app takes no other option" >&2
    exit 2
  fi
  stage_app "$APP" || exit 2
  exit 0
fi

if [ -n "$(git status --porcelain)" ]; then
  echo "stage-card: working tree is dirty; a card must be cut from a committed tree" >&2
  git status --short >&2
  exit 2
fi
SHA="$(git rev-parse --short=12 HEAD)"

# A card built from a branch that lacks the running card's changes would undo
# them on placement; refuse before spending a build on it. A --skip-build card
# comes from a release download, not this checkout's HEAD, so there is nothing
# to compare it against here.
if [ "$SKIP_BUILD" -eq 0 ]; then
  bash "$REPO_ROOT/scripts/check-cmake.sh"
  echo "==> running card's changes"
  ck_aft_check_card_source "$DEPLOY" "$STAGING" stage-card || exit 2
fi

BUILD_START="$(date +%s)"
if [ "$SKIP_BUILD" -eq 0 ]; then
  export AFT_BUILD_GIT_SHA="$(git rev-parse HEAD)"
  unset AFT_BUILD_GIT_SHA_ABSENCE_REASON
  echo "==> cargo build --features wasm-grammars --release -p agent-file-tools (sha $SHA)"
  cargo build --features wasm-grammars --release -p agent-file-tools --bin aft
fi
BIN="target/release/aft"
# Never write the dSYM to "$BIN.dSYM": cargo owns that name as a symlink
# into deps/ and unlinks it on the next build, which fails with EPERM once a
# real bundle sits there (unlink on a directory) and breaks every later
# `cargo build --release` in the checkout (2026-09-18). The generated bundle
# lives beside the binary under a name cargo never touches.
DSYM="target/release/ck-aft-card.dSYM"
if [ "$(uname -s)" = "Darwin" ]; then
  # A card cut from a published release asset (--skip-build) is stripped;
  # its dSYM is the one the release shipped beside it, unpacked to
  # $BIN.dSYM by the operator. Regenerating from stripped bytes would mint
  # a dSYM whose UUID does not match the image and fail the check below.
  if [ "$SKIP_BUILD" -eq 1 ] && [ -d "$BIN.dSYM" ] && [ ! -L "$BIN.dSYM" ]; then
    echo "==> using existing $BIN.dSYM"
    DSYM="$BIN.dSYM"
  elif [ "$SKIP_BUILD" -eq 0 ] && [ -L "$BIN.dSYM" ] && [ -d "$BIN.dSYM" ]; then
    # The release profile packs debug info into cargo's own dSYM and links
    # the binary without a debug map, so running dsymutil on the binary
    # mints a bundle with the right UUID and no DWARF (1.8 MB instead of
    # ~200 MB): it passes the UUID check and symbolicates nothing. Copy
    # cargo's bundle instead (the symlink points into deps/).
    rm -rf "$DSYM"
    ditto "$BIN.dSYM/" "$DSYM"
  else
    rm -rf "$DSYM"
    dsymutil "$BIN" -o "$DSYM"
  fi
fi
# Freshness is asserted, not assumed: a card cut from a binary older than
# this invocation is exactly how a regressed image reached the daemon once.
if [ "$SKIP_BUILD" -eq 0 ] && [ "$(stat -f %m "$BIN")" -lt "$BUILD_START" ]; then
  echo "stage-card: $BIN predates this build invocation; refusing to stage a stale binary" >&2
  exit 2
fi
# The release profile keeps debug info in the dSYM, so a card must carry no
# debug map. Entries here mean the toolchain's debug-info pass failed and the
# build carried on silently (a compiler wrapper that dropped the linker's
# library path did exactly that across the fleet on 2026-10-02), and the card
# would embed this machine's build paths. Apple's strip leaves one N_OPT
# entry named radr://5614542 to mark the binary as stripped (release assets
# carry it); that entry names no file, so it is not counted.
if [ "$(uname -s)" = "Darwin" ]; then
  DEBUG_MAP_ENTRIES="$(nm -a "$BIN" 2>/dev/null | awk '$2 == "-" && !($5 == "OPT" && $6 == "radr://5614542")' | wc -l | tr -d ' ')"
  if [ "${DEBUG_MAP_ENTRIES:-0}" -ne 0 ]; then
    echo "stage-card: $BIN carries $DEBUG_MAP_ENTRIES debug-map entries; refusing to stage an unstripped card" >&2
    exit 2
  fi
fi

mkdir -p "$STAGING"
TMP="$(mktemp "$STAGING/ckdev-aft.tmp.XXXXXX")"
cp "$BIN" "$TMP"
chmod 755 "$TMP"
if [ "$(uname -s)" = "Darwin" ]; then
  # Identifier and team are pinned so macOS grants keyed on them survive
  # across cards; the default identifier derives from content.
  echo "==> signing ($CK_AFT_IDENTIFIER, hardened runtime, $(basename "$CK_AFT_ENTITLEMENTS"))"
  if ! ck_aft_sign "$TMP"; then
    rm -f "$TMP"
    echo "stage-card: signing failed: codesign rejected $CK_AFT_ENTITLEMENTS or the binary" >&2
    exit 2
  fi
  if ! ck_aft_check_signature "$TMP" stage-card; then
    rm -f "$TMP"
    exit 2
  fi
  echo "==> smoke: ONNX Runtime load under the signed card"
  if ! ck_aft_smoke_onnx "$TMP" stage-card; then
    rm -f "$TMP"
    exit 2
  fi

  if ! ck_aft_smoke_grammar "$TMP" stage-card; then
    rm -f "$TMP"
    exit 2
  fi

  check_dsym "$TMP" "$DSYM" || exit 2
  DSYM_ROOT="${AFT_DSYM_DIR:-$HOME/.local/share/cortexkit/aft/dsym}"
  mkdir -p "$DSYM_ROOT"
  DSYM_DEST="$DSYM_ROOT/$DSYM_UUID"
  DSYM_TMP="$(mktemp -d "$DSYM_ROOT/.${DSYM_UUID}.tmp.XXXXXX")"
  ditto "$DSYM" "$DSYM_TMP/aft.dSYM"
  rm -rf "$DSYM_DEST"
  mv "$DSYM_TMP" "$DSYM_DEST"
  echo "    dSYM: $DSYM_DEST/aft.dSYM (UUID $DSYM_UUID)"
  # Each bundle is about 260 MB and only symbolicates crashes of a binary that
  # can still run. Keep the six newest, plus the bundles of the placed card, the
  # rollback images beside it and the three newest staged cards (the supervisor
  # keeps its rollback among those).
  KEEP_UUIDS=" "
  for f in "$(dirname "$DEPLOY")"/ck-aft* $(ls -t "$STAGING" | grep -E '^ck-aft\.[0-9a-f]{16}$' | head -3 | sed "s|^|$STAGING/|"); do
    [ -f "$f" ] || continue
    # Files beside the program, such as its format versions, have no UUID.
    uuid="$(dwarfdump --uuid "$f" 2>/dev/null | awk '/arm64/ { gsub("-", "", $2); print $2; exit }' || true)"
    [ -n "$uuid" ] && KEEP_UUIDS="$KEEP_UUIDS$uuid "
  done
  pruned=0
  for old in $(ls -t "$DSYM_ROOT" | grep -E '^[0-9A-F]{32}$' | tail -n +7); do
    case "$KEEP_UUIDS" in *" $old "*) continue ;; esac
    rm -rf "${DSYM_ROOT:?}/$old"
    pruned=$((pruned + 1))
  done
  echo "    dSYM store: removed $pruned older bundles"
fi
# The storage-floor check runs on the signed temporary binary, the exact bytes
# that would be staged, before the card is moved into staging or recorded in
# ck-aft.current.
STORAGE_ROOT="$(ck_aft_default_storage_root)"
echo "==> storage floor: $STORAGE_ROOT"
if ! ck_aft_check_storage_floor "$TMP" "$STORAGE_ROOT"; then
  rm -f "$TMP"
  exit 2
fi
CARD_REVISION="$(ck_aft_card_revision "$TMP")"
if [ "$SKIP_BUILD" -eq 0 ] && [ "$CARD_REVISION" != "$AFT_BUILD_GIT_SHA" ]; then
  rm -f "$TMP"
  echo "stage-card: built card does not report the expected source revision" >&2
  exit 2
fi
HASH="$(shasum -a 256 "$TMP" | awk '{print $1}')"
CARD="ck-aft.${HASH:0:16}"
# Asked of $TMP, like the storage floor, so the staged card itself never runs.
if ! ck_aft_write_format_versions "$STAGING" "$CARD" "$TMP"; then
  rm -f "$TMP"
  exit 2
fi
mv "$TMP" "$STAGING/$CARD"
# The sidecar is written from the final name so `shasum -c` matches as-is.
# The placer verifies `$CARD.sha256`; the `.postsign` copy keeps the name
# release.sh and dev-rebuild.sh write for their own builds.
(cd "$STAGING" && shasum -a 256 "$CARD" > "$CARD.sha256" && shasum -c "$CARD.sha256" >/dev/null \
  && cp "$CARD.sha256" "$CARD.sha256.postsign")
# The commit this card was built from, for the next card's source check
# (lib/card-source-gate.sh) once this one is running.
if [ "$SKIP_BUILD" -eq 0 ]; then
  git rev-parse HEAD > "$STAGING/$CARD.source"
fi
# Owner declaration of the current card, so the placement gate reads it as
# declared rather than inferring the newest card from mtimes. One shasum-shaped
# line plus a UTC stamp; the gate treats it as inert if absent.
CURRENT_STAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ "$KEEP_CURRENT" -eq 1 ]; then
  echo "==> ck-aft.current left as: $(cat "$STAGING/ck-aft.current" 2>/dev/null || echo '(absent)')"
  echo "    to declare this card later, rerun staging without --keep-current"
else
  ck_aft_declare_card "$STAGING" "$CARD" "$HASH" "$CARD_REVISION" "$CURRENT_STAMP"
fi

VERSION_BINARY="$(mktemp "$STAGING/ckdev-aft.version.XXXXXX")"
cp "$STAGING/$CARD" "$VERSION_BINARY"
chmod 755 "$VERSION_BINARY"
VERSION="$("$VERSION_BINARY" --version 2>/dev/null | head -1)"
rm -f "$VERSION_BINARY"
echo "==> card: $STAGING/$CARD"
echo "    sha256: $HASH"
echo "    self-report: $VERSION (source $SHA)"

if [ "${#DISCRIMINATORS[@]}" -gt 0 ]; then
  echo "==> discriminators (card / running image at $DEPLOY)"
  fail=0
  for d in "${DISCRIMINATORS[@]}"; do
    card_n="$(grep -a -c -F -- "$d" "$STAGING/$CARD" || true)"
    live_n=0
    [ -f "$DEPLOY" ] && live_n="$(grep -a -c -F -- "$d" "$DEPLOY" || true)"
    printf '    %-48s card=%s live=%s\n' "$d" "$card_n" "$live_n"
    if [ "$card_n" -eq 0 ]; then
      echo "    ^ absent from the card: this build does not carry it" >&2
      fail=1
    fi
  done
  [ "$fail" -eq 0 ] || exit 3
fi

echo "==> hand SUBC: $CARD ($HASH) in $STAGING"
