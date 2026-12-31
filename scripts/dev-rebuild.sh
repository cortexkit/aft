#!/usr/bin/env bash
# Build a local AFT release binary with the shipped grammar feature.
#
# What this does:
#   1. Reads the workspace version from crates/aft/Cargo.toml
#   2. Builds the Rust release binary
#   3. Ad-hoc-signs the binary on macOS so Gatekeeper does not kill it
#   4. Prints the binary path and version
#
# Pass --skip-rust to use an existing release build.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

SKIP_RUST=0
for arg in "$@"; do
  case "$arg" in
    --skip-rust) SKIP_RUST=1 ;;
    -h|--help)
      printf '%s\n' 'Usage: scripts/dev-rebuild.sh [--skip-rust]' \
        'Build and verify a local AFT release binary with the shipped grammars.'
      exit 0
      ;;
    *)
      echo "unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

# Read version from the canonical source (Cargo.toml).
VERSION="$(awk -F'"' '/^version = / {print $2; exit}' crates/aft/Cargo.toml)"
if [[ -z "$VERSION" ]]; then
  echo "error: could not read version from crates/aft/Cargo.toml" >&2
  exit 1
fi

BINARY_PATH="${CARGO_TARGET_DIR:-target}/release/aft"

echo "==> workspace version: v${VERSION}"
echo "==> build output:     ${BINARY_PATH}"
echo

# 1. Rust release binary
if [[ "$SKIP_RUST" -eq 0 ]]; then
  echo "==> building Rust release binary"
  bash scripts/check-cmake.sh
  cargo build --release -p agent-file-tools --features wasm-grammars
  echo
else
  echo "==> skipping Rust build (--skip-rust)"
  if [[ ! -f "$BINARY_PATH" ]]; then
    echo "error: --skip-rust requires $BINARY_PATH to exist already" >&2
    exit 1
  fi
fi

if [[ "$(uname -s)" == "Darwin" ]]; then
  echo "==> ad-hoc signing for macOS"
  # Pin the signing identifier to the deploy name: the default identifier is
  # content-derived (name + hash), so every rebuild mints a new one and any
  # macOS grant keyed to the identifier (TCC etc.) silently dies per stage.
  codesign --force --sign - --identifier "$(basename "$BINARY_PATH")" "$BINARY_PATH"
  # Post-sign digest sidecar: ad-hoc signing shifts the bytes, so any later
  # placement verification must compare against the digest AFTER signing.
  # Emitting it next to the binary moves that rule from operator memory into
  # artifact shape - the file carries the correct comparison value. Written in
  # `shasum -c` form (`<hash>  <basename>`) because that is the command the
  # placer runs from the staging directory; a bare hash is refused by it.
  (cd "$(dirname "$BINARY_PATH")" && shasum -a 256 "$(basename "$BINARY_PATH")" > "$(basename "$BINARY_PATH").sha256.postsign")

  # Save the debug symbols under the signed binary's hash. `ditto` follows
  # Cargo's symlink to the dSYM bundle, so the symbols remain available after
  # another build replaces the binary.
  if [[ -d "$BINARY_PATH.dSYM" ]]; then
    PRESWAP_DIR="${HOME}/.local/share/cortexkit/aft/preswap-evidence"
    BIN_SHA="$(shasum -a 256 "$BINARY_PATH" | awk '{print $1}' | cut -c1-8)"
    mkdir -p "$PRESWAP_DIR"
    ditto "$BINARY_PATH.dSYM" "$PRESWAP_DIR/aft-${BIN_SHA}.dSYM"
    echo "    dSYM -> $PRESWAP_DIR/aft-${BIN_SHA}.dSYM"
  else
    echo "    (no dSYM found at $BINARY_PATH.dSYM; skipping)"
  fi
fi
echo

# Verify the native binary's version.
echo "==> verifying release binary"
REPORTED_VERSION="$("$BINARY_PATH" --version 2>&1)"
echo "    ${REPORTED_VERSION}"

if ! echo "$REPORTED_VERSION" | grep -q "$VERSION"; then
  echo "warning: release binary version mismatch (expected ${VERSION})" >&2
fi

echo
echo "==> done"
echo
echo "Binary:"
echo "  ${BINARY_PATH}"
