#!/usr/bin/env bash
# Run from the release source checkout, which may predate this helper on retries.
# Match the release job's default bash -e shell: the already-exists fallback
# tests dry-run output even when cargo exits nonzero, using grep's exit status.
set -eu

TAG="${1:?Usage: publish-crates.sh <vX.Y.Z>}"
if [[ ! "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[[:alnum:].-]+)?(\+[[:alnum:].-]+)?$ ]]; then
  echo "::error::Expected a release tag (vX.Y.Z), got $TAG" >&2
  exit 1
fi

# Older tags lack the split crates. Check the tagged checkout's tracked manifests
# before version-sync or any upload so a broken split cannot publish partially.
python3 - "$TAG" <<'PY'
from pathlib import Path
import subprocess
import sys
import tomllib

missing = {}
for crate in ("aft-compress", "aft-net", "aft-documents", "aft-edit", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install", "aft-engine", "aft-tools", "aft-subc"):
    manifest = Path("crates") / crate / "Cargo.toml"
    if not manifest.is_file():
        missing[crate] = manifest
if not missing:
    sys.exit(0)

paths = subprocess.check_output(
    ["git", "ls-files", "-z", "--", "Cargo.toml", ":(glob)**/Cargo.toml"], text=True
)
for path in filter(None, paths.split("\0")):
    manifest_path = Path(path)
    with manifest_path.open("rb") as source:
        manifest = tomllib.load(source)
    workspace = manifest.get("workspace", {})
    names = {manifest.get("package", {}).get("name")}
    local_paths = {
        (manifest_path.parent / member).resolve()
        for key in ("members", "default-members")
        for member in workspace.get(key, [])
    }
    for table in (manifest, workspace, *manifest.get("target", {}).values()):
        for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, spec in table.get(kind, {}).items():
                if isinstance(spec, dict):
                    name = spec.get("package", name)
                    if "path" in spec:
                        local_paths.add((manifest_path.parent / spec["path"]).resolve())
                names.add(name)

    for crate, missing_path in missing.items():
        if crate in names or missing_path.parent.resolve() in local_paths:
            sys.exit(f"::error::{sys.argv[1]} requires {crate} but is missing {missing_path} (declared in {path})")
PY

# Cargo must publish the requested tag's version, not a stale manifest version.
GITHUB_REF_NAME="$TAG" node scripts/version-sync.mjs --from-tag
TAG_VERSION="${TAG#v}"
CARGO_VERSION=$(grep '^version' crates/aft/Cargo.toml | head -1 | sed -E 's/version = "([^"]+)"/\1/')
if [ "$TAG_VERSION" != "$CARGO_VERSION" ]; then
  echo "::error::Tag $TAG wants $TAG_VERSION but Cargo.toml has $CARGO_VERSION after version-sync. version-sync.mjs broken?" >&2
  exit 1
fi

# Publish one crate. A version that already exists counts as published, so a
# rerun of the same tag picks up where a partial publication stopped. crates.io
# limits how many new crates one account can create in a short time and answers
# 429 with the time to try again; wait for that time instead of failing the
# release (0.69.0 was the first release of aft-engine, aft-tools and aft-subc).
# The index can also show a crate that was just uploaded minutes later, longer
# than Cargo waits for it. The next crate then can't find this release's version
# of its dependency (0.80.0), so that is tried again as well.
publish_crate() {
  local package="$1" output until wait_s attempt ec
  for attempt in 1 2 3 4 5 6; do
    ec=0
    output=$(cargo publish --package "$package" 2>&1) || ec=$?
    printf '%s\n' "$output" >&2
    if [[ "$ec" = 0 ]]; then
      return 0
    fi
    if cargo publish --package "$package" --dry-run 2>&1 | grep -q "already exists"; then
      return 0
    fi
    until=$(printf '%s\n' "$output" | grep -oE 'try again after [A-Za-z]{3}, [0-9]{1,2} [A-Za-z]{3} [0-9]{4} [0-9:]{8} GMT' | tail -1 | sed 's/^try again after //' || true)
    if [[ -z "$until" && "$attempt" != 6 ]] &&
      grep -qF "\"=$CARGO_VERSION\"\`" <<<"$output" &&
      grep -qF "candidate versions found which didn't match" <<<"$output"; then
      echo "::notice::crates.io's index doesn't show a dependency of $package yet; trying again"
      sleep 30
      continue
    fi
    if [[ -z "$until" || "$attempt" = 6 ]]; then
      return "$ec"
    fi
    wait_s=$(python3 -c 'import email.utils, sys, time; print(int(email.utils.parsedate_to_datetime(sys.argv[1]).timestamp() - time.time()) + 30)' "$until")
    if (( wait_s > 3600 )); then
      echo "::error::crates.io asks $package to wait until $until, more than an hour" >&2
      return "$ec"
    fi
    (( wait_s > 30 )) || wait_s=30
    echo "::notice::crates.io rate limit for $package; retrying after $until (${wait_s}s)"
    sleep "$wait_s"
  done
}

# Publish path dependencies first so the main crate can resolve them on crates.io.
# The split crates are absent from older tags, which a retry may publish.
publish_crate aft-tokenizer
publish_crate aft-secret-rules
publish_crate aft-store
sleep 30
publish_crate aft-base
if [[ -f crates/aft-compress/Cargo.toml ]]; then sleep 30; publish_crate aft-compress; fi
if [[ -f crates/aft-net/Cargo.toml ]]; then sleep 30; publish_crate aft-net; fi
sleep 30
publish_crate aft-db
sleep 30
publish_crate aft-parse
if [[ -f crates/aft-documents/Cargo.toml ]]; then sleep 30; publish_crate aft-documents; fi
if [[ -f crates/aft-edit/Cargo.toml ]]; then sleep 30; publish_crate aft-edit; fi
if [[ -f crates/aft-index/Cargo.toml ]]; then sleep 30; publish_crate aft-index; fi
if [[ -f crates/aft-inspect/Cargo.toml ]]; then sleep 30; publish_crate aft-inspect; fi
if [[ -f crates/aft-github/Cargo.toml ]]; then sleep 30; publish_crate aft-github; fi
if [[ -f crates/aft-shell/Cargo.toml ]]; then sleep 30; publish_crate aft-shell; fi
if [[ -f crates/aft-lsp-install/Cargo.toml ]]; then sleep 30; publish_crate aft-lsp-install; fi
if [[ -f crates/aft-engine/Cargo.toml ]]; then sleep 30; publish_crate aft-engine; fi
if [[ -f crates/aft-tools/Cargo.toml ]]; then sleep 30; publish_crate aft-tools; fi
if [[ -f crates/aft-subc/Cargo.toml ]]; then sleep 30; publish_crate aft-subc; fi

# Allow the dependency versions to propagate to crates.io's sparse index before the
# main crate's verification resolves them.
sleep 30
publish_crate agent-file-tools
