#!/usr/bin/env bash
# Operator tooling runs through the real GitHub CLI (gh); the shim is only for AI agent commands.
set -euo pipefail

# Keep branch switches and failed preparation changes out of the operator's
# checkout. The driver removes its disposable worktree on every normal exit.
if [[ "${AFT_RELEASE_WORKTREE:-}" != 1 ]]; then
  exec python3 "$(dirname "$0")/lib/release_queue.py" run "$@"
fi

# release.sh — Tag and push a new AFT release
#
# Usage:
#   ./scripts/release.sh 0.2.0        # release v0.2.0
#   ./scripts/release.sh 0.2.0 --dry  # preview without committing/pushing
#   ./scripts/release.sh 0.2.0 --tag-commit <sha>  # resume: tag a later test-only fix
#   ./scripts/release.sh --retry-from v0.2.0 0.2.1 --fix <commit> [--fix <commit> ...] [--notes-file <path>]
#
# What it does:
#   1. Validates the version is semver
#   2. Checks for clean working tree (no uncommitted changes)
#   3. Syncs version across all 7 package files
#   4. Commits the version bump
#   5. Opens the release PR and waits for queue integration
#   6. Checks the merge-queue or main push run for the exact final merge commit, then tags it
#      (--tag-commit: a later main commit that changes only tests, checked the same way)
#   7. CI takes over: gate on that green tests.yml run → build → publish npm +
#      GitHub release (release.yml does not rerun the tests)

VERSION="${1:-}"
DRY=""
LEGACY_ARGS=()
TAG_ARGS=()
if [[ $# -gt 0 ]]; then shift; fi
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry) DRY=--dry ;;
    --legacy-merge) LEGACY_ARGS+=(--legacy-merge) ;;
    --tag-commit)
      if [[ $# -lt 2 ]]; then echo "--tag-commit needs a commit" >&2; exit 2; fi
      TAG_ARGS+=(--tag-commit "$2"); shift ;;
    *) echo "Unknown release option: $1" >&2; exit 2 ;;
  esac
  shift
done

if [[ -z "$VERSION" ]]; then
  echo "Usage: ./scripts/release.sh <version> [--dry]"
  echo "  e.g. ./scripts/release.sh 0.2.0"
  exit 1
fi

if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.]+)?(\+[a-zA-Z0-9.]+)?$ ]]; then
  echo "Error: '$VERSION' is not valid semver (expected X.Y.Z)"
  exit 1
fi

TAG="v$VERSION"
RESUME_RELEASE=0
# The helper comes from the checkout running the release, not from the
# worktree: resuming checks out the release branch there, and that branch's
# copy of the release tooling can predate a tooling change the resume needs.
RELEASE_QUEUE="$(cd "$(dirname "$0")" && pwd)/lib/release_queue.py"

RELEASE_STATE="$(git rev-parse --git-common-dir)/aft-release/$TAG.json"
if [[ -f "$RELEASE_STATE" ]]; then
  PHASE=$(python3 "$RELEASE_QUEUE" phase "$VERSION")
  if [[ "$PHASE" == prepared ]]; then RESUME_RELEASE=1; fi
else
  if git show-ref --verify --quiet "refs/tags/$TAG" || git ls-remote --exit-code --tags origin "refs/tags/$TAG" >/dev/null 2>&1; then
    echo "Error: tag '$TAG' exists without this release's PR checkpoint; refusing to reuse it" >&2
    exit 1
  fi
fi

if [[ ${#TAG_ARGS[@]} -gt 0 && "$RESUME_RELEASE" != 1 ]]; then
  echo "Error: --tag-commit only resumes a release whose PR already landed" >&2
  exit 1
fi

# Check for clean working tree
if [[ -n "$(git status --porcelain)" ]]; then
  echo "Error: working tree is not clean — commit or stash changes first"
  git status --short
  exit 1
fi

# Resume only the saved dedicated branch; never manufacture a second bump/PR.
if [[ -f "$RELEASE_STATE" && "$DRY" != --dry ]]; then
  python3 "$RELEASE_QUEUE" resume "$VERSION"
fi
BRANCH=$(git branch --show-current)
if [[ ! -f "$RELEASE_STATE" && "$BRANCH" != main && -n "$BRANCH" ]]; then
  echo "Error: a new release must start on main" >&2
  exit 1
fi

echo ""
echo "  Releasing AFT $TAG"
echo "  ─────────────────────"
echo ""

if [[ "$DRY" == "--dry" ]]; then
  echo "→ PR landing preconditions..."
  python3 "$RELEASE_QUEUE" dry-landing "$VERSION"
fi

push_release() {
  echo "→ Landing the release PR, checking exact-SHA queue or main push CI, then tagging..."
  # macOS ships bash 3.2, where "${arr[@]}" of an empty array fails under set -u.
  python3 "$RELEASE_QUEUE" publish "$VERSION" ${LEGACY_ARGS[@]+"${LEGACY_ARGS[@]}"} \
    ${TAG_ARGS[@]+"${TAG_ARGS[@]}"}
  echo "  ✓ Released $TAG"
  echo "  → GitHub Actions will now: enforce exact-SHA release gate → build → publish"
}

if [[ "$RESUME_RELEASE" == "1" ]]; then
  echo "→ Resume mode: keeping the prepared release PR and waiting for exact-main-SHA evidence."
  if [[ "$DRY" == "--dry" ]]; then
    echo "[DRY RUN] Would resume the saved release PR and tag its green final merge OID."
    exit 0
  fi
  echo ""
  push_release
  exit 0
fi

# ─── Static release-content checks ───
#
# Run BEFORE the dry-run early-exit so `release.sh <ver> --dry` also catches
# missing release notes and stale announcement text. These checks don't
# mutate anything; they're pure read-only validation.
#
# We keep forgetting to update the in-plugin "what's new" dialog for new
# minor releases. The dialog text lives in `ANNOUNCEMENT_VERSION` and
# `ANNOUNCEMENT_FEATURES` constants in both plugin entry files, and it
# only re-fires when `ANNOUNCEMENT_VERSION` is bumped (PLUGIN_VERSION
# alone doesn't trigger it — that's by design so patch releases don't
# spam dismissed dialogs).
#
# Release notes drafts live at `.alfonso/release-notes/v$VERSION.md` per
# the standing workflow rule; CI uses this exact path as the GitHub
# release body. Missing notes mean we'd ship blank GitHub + Discord
# release announcements.
echo "→ Release-content checks..."

NOTES_FILE=".alfonso/release-notes/v$VERSION.md"
if [[ ! -s "$NOTES_FILE" ]]; then
  echo "Error: release notes draft missing or empty at $NOTES_FILE"
  echo "  → Drafts must exist BEFORE release.sh runs. See standing workflow rule."
  LATEST_PRIOR=$(find .alfonso/release-notes -name 'v*.md' 2>/dev/null | sed 's|.*/v||;s|\.md$||' | sort -V | tail -1 || true)
  if [[ -n "$LATEST_PRIOR" ]]; then
    echo "  → Copy a prior release's notes as a template and edit:"
    echo "    cp .alfonso/release-notes/v${LATEST_PRIOR}.md $NOTES_FILE"
  fi
  exit 1
fi

# GitHub renders release bodies with breaks:true, so a paragraph hard-wrapped
# at 80 columns ships as a column of ragged short lines. It looks correct in an
# editor and only manifests on the published page. v0.57.1 went out that way.
if ! node scripts/check-release-notes.mjs "$NOTES_FILE"; then
  echo "  → Release notes would render with stray line breaks on GitHub. Fix and retry."
  exit 1
fi

ANN_OC=$(grep -oE 'ANNOUNCEMENT_VERSION = "[^"]*"' packages/opencode-plugin/src/index.ts 2>/dev/null | head -1 | sed -E 's/.*"([^"]*)"/\1/')
ANN_PI=$(grep -oE 'ANNOUNCEMENT_VERSION = "[^"]*"' packages/pi-plugin/src/index.ts 2>/dev/null | head -1 | sed -E 's/.*"([^"]*)"/\1/')

if [[ -z "$ANN_OC" ]] || [[ -z "$ANN_PI" ]]; then
  echo "Error: could not find ANNOUNCEMENT_VERSION constant in one of:"
  echo "  packages/opencode-plugin/src/index.ts -> '$ANN_OC'"
  echo "  packages/pi-plugin/src/index.ts        -> '$ANN_PI'"
  echo "  → Either the constant was renamed or the file moved. Update this check."
  exit 1
fi

# Drift detection — both plugins must always agree, regardless of patch vs minor.
if [[ "$ANN_OC" != "$ANN_PI" ]]; then
  echo "Error: ANNOUNCEMENT_VERSION drift between plugins:"
  echo "  opencode-plugin: '$ANN_OC'"
  echo "  pi-plugin:       '$ANN_PI'"
  echo "  → Both plugins must show the same release announcement. Fix and retry."
  exit 1
fi

# For X.Y.0 minor (or major) releases, require ANNOUNCEMENT_VERSION == $VERSION.
# Patch releases keep the prior announcement so previously-dismissed dialogs
# don't re-fire — that's intentional.
PATCH_LEVEL="${VERSION##*.}"
if [[ "$PATCH_LEVEL" == "0" ]] && [[ "$ANN_OC" != "$VERSION" ]]; then
  echo "Error: cutting minor release v$VERSION but ANNOUNCEMENT_VERSION is still '$ANN_OC'"
  echo ""
  echo "  Update BOTH plugins to surface a fresh 'what's new' dialog for v$VERSION:"
  echo "    packages/opencode-plugin/src/index.ts  (ANNOUNCEMENT_VERSION + ANNOUNCEMENT_FEATURES)"
  echo "    packages/pi-plugin/src/index.ts        (ANNOUNCEMENT_VERSION + ANNOUNCEMENT_FEATURES)"
  echo ""
  echo "  ANNOUNCEMENT_FEATURES is a string[] of user-facing bullet points — short, no internal noise."
  echo "  ANNOUNCEMENT_FOOTER already carries the Discord invite, so no need to repeat it in features."
  echo ""
  echo "  To skip this check (e.g. emergency patch tagged as a minor by mistake):"
  echo "    SKIP_ANNOUNCEMENT_CHECK=1 ./scripts/release.sh $VERSION"
  if [[ "${SKIP_ANNOUNCEMENT_CHECK:-}" != "1" ]]; then
    exit 1
  fi
  echo "  (skipping because SKIP_ANNOUNCEMENT_CHECK=1)"
fi

echo "    ✓ release notes draft present ($NOTES_FILE)"
echo "    ✓ announcement version: $ANN_OC (both plugins)"
echo ""

# Step 1: Sync versions
if [[ "$DRY" == "--dry" ]]; then
  echo "→ Version sync (dry run):"
  bun scripts/version-sync.mjs "$VERSION" --dry-run
  echo ""
  echo "[DRY RUN] Would open the release PR, wait for its final main push CI, and tag that merge OID."
  exit 0
fi

if [[ ! -f "$RELEASE_STATE" ]]; then
  python3 "$RELEASE_QUEUE" start "$VERSION"
fi

# Attribution is explicit because operators may prepare a release without the
# managed agent commit hook. Agent delivery PRs still require every trailer.
RELEASE_COAUTHOR=$(python3 scripts/landing-policy.py --coauthor)
echo "→ Running pre-release checks..."
echo ""

# Fast static checks FIRST — they take seconds and catch the cheap mistakes
# (lint/format/types) that otherwise only surface AFTER the ~15min cargo test
# + docker e2e have already run. Fail fast on the cheap stuff.
echo "  bun lint..."
bun run lint 2>&1 || { echo "Error: Lint failed"; exit 1; }

echo "  bun typecheck..."
bun run typecheck 2>&1 || { echo "Error: Typecheck failed"; exit 1; }

echo "  cargo fmt --check..."
cargo fmt --check 2>&1 || { echo "Error: cargo fmt --check failed (run 'cargo fmt')"; exit 1; }

# crates.io refuses any upload over 10 MiB, and it only says so at the final
# publish step, after the tag and every build (0.63.3 was lost that way).
# Packaging without verification takes seconds and compiles nothing.
echo "  crates.io package sizes..."
crate_limit=$((10 * 1024 * 1024))
crate_dir=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/package
release_crates=(aft-tokenizer aft-secret-rules aft-store aft-base aft-compress aft-net aft-db aft-parse aft-edit aft-index aft-inspect aft-github aft-shell aft-engine aft-tools aft-subc agent-file-tools)
# Package the crates in one command: a crate whose path dependency is not on
# crates.io yet (aft-store before its first release) only packages when cargo
# resolves that dependency from the other packages in the same run, as the
# release workflow's `cargo publish --dry-run -p ...` does.
package_args=()
for crate in "${release_crates[@]}"; do package_args+=(-p "$crate"); done
cargo package "${package_args[@]}" --no-verify --allow-dirty -q >/dev/null 2>&1 || {
  echo "Error: cargo package ${package_args[*]} failed; run it to see why"; exit 1;
}
for crate in "${release_crates[@]}"; do
  crate_file=$(ls -t "$crate_dir"/"$crate"-*.crate | head -1)
  crate_bytes=$(wc -c <"$crate_file" | tr -d ' ')
  if [ "$crate_bytes" -ge "$crate_limit" ]; then
    echo "Error: $crate packages to $crate_bytes bytes; crates.io refuses uploads of $crate_limit bytes or more"
    echo "  ↳ keep test-only files out of the crate with 'exclude' in its Cargo.toml"
    exit 1
  fi
  echo "    $crate: $crate_bytes bytes"
done

# Validate publication inputs before spending time on the release suites.
# Snapshots are disposable; only source and release policy belong in Git.
# The final candidate snapshot is prepared after the version commit below.
release_line="$(printf '%s' "$VERSION" | cut -d. -f1,2)"
line_slug="v${release_line//./}"
gate_script="scripts/release-gate-${line_slug}.mjs"
if [[ ! -f "$gate_script" && -f "scripts/release-gate-v049.mjs" ]]; then
  gate_script="scripts/release-gate-v049.mjs"
fi
if [[ -f "$gate_script" ]]; then
  echo "  publication inputs ($gate_script)..."
  node "$gate_script" --check-inputs || {
    echo "Error: publication inputs failed; fix the source, generated schema, policy, or reviewed vocabulary allowlist"
    exit 1
  }
fi

# Slow checks AFTER the fast ones pass.
#
# TRUST_CI=1: skip the local Rust/JS/docker test re-run when CI is already
# green on EXACTLY this commit. The local suite duplicates CI's coverage and on
# macOS randomly loses 30-90 minutes to first-exec cost on freshly built
# binaries (see scripts/rust-test-gate.sh); CI on the same SHA is strictly more
# coverage (3 OS × unit + e2e). Verified, never assumed: gh must report a
# completed successful run for HEAD's SHA.
if [ "${TRUST_CI:-}" = "1" ]; then
  source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/operator-gh.sh" || exit 1
  head_sha=$(git rev-parse HEAD)
  ci_ok=$("$OPERATOR_GH" run list --commit "$head_sha" --workflow Tests --json status,conclusion \
    --jq '[.[] | select(.status == "completed" and .conclusion == "success")] | length' 2>/dev/null || echo 0)
  if [ "${ci_ok:-0}" -ge 1 ]; then
    echo "  TRUST_CI: CI is green on $head_sha — skipping local Rust/JS/docker test re-run"
    SKIP_RUST_TESTS=1
    SKIP_JS_TESTS=1
    SKIP_DOCKER_E2E=1
  else
    echo "Error: TRUST_CI=1 but no completed successful Tests run found for $head_sha"
    echo "  ↳ push the commit, let CI finish green, then retry (or drop TRUST_CI)."
    exit 1
  fi
fi

if [ "${SKIP_RUST_TESTS:-}" = "1" ]; then
  echo "  (skipping local cargo tests — SKIP_RUST_TESTS=1)"
  echo "  ↳ Exact-SHA queue or main push CI still gates publication."
else
  echo "  rust test gate (unit on libtest, integration on nextest, watcher isolated)..."
  ./scripts/rust-test-gate.sh 2>&1 || { echo "Error: Rust tests failed"; exit 1; }
fi

if [ "${SKIP_JS_TESTS:-}" = "1" ]; then
  echo "  (skipping plugin tests — SKIP_JS_TESTS=1)"
else
  echo "  bun test..."
  bun run test 2>&1 || { echo "Error: Plugin tests failed"; exit 1; }
fi

if [ "${SKIP_DOCKER_E2E:-}" = "1" ]; then
  echo "  (skipping docker e2e — SKIP_DOCKER_E2E=1)"
elif command -v docker &>/dev/null && docker info &>/dev/null 2>&1; then
  echo "  docker e2e (Linux x64)..."
  # This trap is cleared below once the e2e run passes, so any exit while it is
  # set is a failure. macOS /bin/bash 3.2 exits 0 when `set -eu` aborts on an
  # unbound name under an EXIT trap, so a 0 seen here becomes exit 1.
  cleanup_fixture() {
    local status=$?
    rm -f tests/docker/fixtures/aft-linux-x64
    rm -rf tests/docker/fixtures/npm-packs
    [ "$status" -ne 0 ] || status=1
    exit "$status"
  }
  trap cleanup_fixture EXIT
  # Build Linux x64 binary in Docker
  docker build --platform linux/amd64 -t aft-build-linux -f tests/docker/Dockerfile.build-linux . --quiet 2>&1 || { echo "Error: Docker Linux build failed"; exit 1; }
  # Extract binary to fixtures
  CID=$(docker create --platform linux/amd64 aft-build-linux true)
  docker cp "$CID:/build/target/release/aft" tests/docker/fixtures/aft-linux-x64
  docker rm "$CID" > /dev/null
  # Pack local plugin artifacts so the E2E image installs the code under test
  # (real package.json + dist + deps) instead of the published @latest plugin.
  # The Dockerfile COPYs tests/docker/fixtures/npm-packs/*.tgz; CI does the same
  # in _e2e-suite.yml. Without this the E2E image build fails on a missing dir.
  rm -rf tests/docker/fixtures/npm-packs
  mkdir -p tests/docker/fixtures/npm-packs
  npm pack ./packages/aft-bridge --pack-destination tests/docker/fixtures/npm-packs >/dev/null 2>&1 || { echo "Error: npm pack aft-bridge failed"; exit 1; }
  npm pack ./packages/opencode-plugin --pack-destination tests/docker/fixtures/npm-packs >/dev/null 2>&1 || { echo "Error: npm pack opencode-plugin failed"; exit 1; }
  # Build E2E test image
  docker build --platform linux/amd64 -t aft-e2e-linux-x64 -f tests/docker/Dockerfile.linux-x64 . --quiet 2>&1 || { echo "Error: Docker E2E image build failed"; exit 1; }
  # Run E2E test
  docker run --rm --platform linux/amd64 aft-e2e-linux-x64 2>&1 || { echo "Error: Docker E2E tests failed"; exit 1; }
  # Clean up extracted binary + packed tarballs (don't commit them)
  rm -f tests/docker/fixtures/aft-linux-x64
  rm -rf tests/docker/fixtures/npm-packs
  trap - EXIT
  echo "  ✓ Docker E2E passed"
else
  echo "  (skipping docker e2e — Docker not available)"
fi

echo "  ✓ All checks passed"
echo ""

echo "→ Syncing versions to $VERSION..."
bun scripts/version-sync.mjs "$VERSION"
echo ""

# Refresh bun.lock so workspace package versions match the bumped
# package.json files. Without this, CI's `bun install --frozen-lockfile`
# fails because the lockfile still pins the old versions.
echo "→ Refreshing bun.lock..."
bun install --silent 2>&1 || { echo "Error: bun install failed after version sync"; exit 1; }
echo ""

# Refresh Cargo.lock the same way: version-sync bumps workspace Cargo.toml
# versions, and without a lock refresh every later cargo invocation re-dirties
# the tree with two-line version drift (which also blocks mason dispatch on a
# dirty parent). --offline: the bump only renames workspace members.
echo "→ Refreshing Cargo.lock..."
cargo update -w --offline --quiet || { echo "Error: cargo update failed after version sync"; exit 1; }
echo ""

# Regenerate the JSON Schema asset so editor `$schema` URLs always resolve
# to a schema that matches the shipped config surface for this release. It
# runs after the Cargo.lock refresh because `--locked` refuses a lock file that
# still names the previous workspace versions.
echo "→ Rebuilding aft.schema.json..."
cargo run --locked --quiet -p agent-file-tools --example aft-settings-schema > assets/aft.schema.json
echo ""

# Recapture the config parity goldens at the new version. Some config keys are
# refused only from a given release (for example `callgraph_chunk_size` from
# 0.67), so the TypeScript loader's answer for those cases changes with the
# version bump, and the Rust parity test would fail on the bump commit if the
# goldens still held the previous release's answer. The capture needs the
# bridge's built output to resolve `@cortexkit/aft-bridge`.
echo "→ Recapturing config parity fixtures..."
(cd packages/aft-bridge && bun run build >/dev/null) || { echo "Error: aft-bridge build failed before parity capture"; exit 1; }
bun scripts/capture-config-parity.ts >/dev/null || { echo "Error: config parity capture failed after version sync"; exit 1; }
echo ""

# Step 2: Commit (skip if versions were already at target)
echo "→ Committing version bump..."
git add -A
if git diff --cached --quiet; then
  echo "  (no changes — versions already at $VERSION)"
else
  git commit -m "release: $TAG" -m "Co-authored-by: $RELEASE_COAUTHOR"
fi

# Freeze and validate the exact committed candidate before tagging. The publish
# workflow independently prepares the same records from the tagged source and
# retains them as an artifact; neither path commits branch-dependent digests.
if [[ -f "$gate_script" ]]; then
  (
    mkdir -p target/scratch
    snapshot_dir="$(mktemp -d "target/scratch/aft-release-publication.XXXXXX")"
    # Under macOS /bin/bash 3.2 an unbound name aborts this subshell with status
    # 0 while the EXIT trap is set, which would pass the gate unrun. The trap
    # keeps a nonzero status and fails a 0 unless both gate runs finished.
    gates_finished=0
    cleanup_snapshot() {
      local status=$?
      rm -rf "$snapshot_dir"
      if [ "$status" -eq 0 ] && [ "$gates_finished" != 1 ]; then status=1; fi
      exit "$status"
    }
    trap cleanup_snapshot EXIT
    node "$gate_script" --prepare --snapshot-dir "$snapshot_dir" --candidate || exit 1
    node "$gate_script" --snapshot-dir "$snapshot_dir" --candidate || exit 1
    gates_finished=1
  ) || { echo "Error: committed release candidate failed publication gates"; exit 1; }
fi

python3 "$RELEASE_QUEUE" checkpoint "$VERSION"

# Build the prepared bump locally; create no tag before final main CI succeeds.
echo "→ Rebuilding local binary with new version..."
# RUSTC_WRAPPER is cleared: the 0.56.2 cut wedged for minutes inside an sccache
# client that held an idle socket while the server compiled other seats' crates;
# the release link is a single crate and gains nothing from the cache.
bash scripts/check-cmake.sh
RUSTC_WRAPPER= cargo build --features wasm-grammars --release -p agent-file-tools --quiet 2>&1 || { echo "Error: Release build failed"; exit 1; }

# Update versioned cache only — never write to the flat cache path because
# other instances may be running a binary from there.
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/aft/bin"
if mkdir -p "$CACHE_DIR/$TAG" && cp target/release/aft "$CACHE_DIR/$TAG/aft" 2>/dev/null; then
  # macOS Sequoia SIGKILLs a freshly-built linker-signed-only binary on exec
  # (Gatekeeper/library validation). cargo's output is only linker-signed, so
  # ad-hoc re-sign it — mirroring dev-rebuild.sh — or the running session's
  # next bridge spawn dies with "Binary killed by SIGKILL".
  if [[ "$(uname -s)" == "Darwin" ]]; then
    # --identifier pins the signing identity to the file name; the default is
    # content-derived, so identifier-keyed macOS grants die on every release.
    codesign --force --sign - --identifier aft "$CACHE_DIR/$TAG/aft" 2>/dev/null || true
    # Post-sign digest sidecar: ad-hoc signing shifts the bytes, so placement
    # verification must compare against the digest AFTER signing, never the
    # published-asset checksum. The sidecar carries the correct value so the
    # rule lives in the artifact, not in operator memory, in `shasum -c` form
    # (`<hash>  <basename>`) because that is the command the placer runs.
    (cd "$CACHE_DIR/$TAG" && shasum -a 256 aft > aft.sha256.postsign)

    # Generate the dSYM from this exact build, then key the durable profile store
    # by the dSYM's own LC_UUID. A requested UUID must never become a directory
    # name for an artifact whose DWARF advertises a different UUID.
    # Never write to target/release/aft.dSYM: cargo owns that name as a
    # symlink into deps/ and unlinks it on the next build, which fails with
    # EPERM once a real bundle sits there and breaks every later release build
    # in the checkout. The generated bundle takes a name cargo never touches.
    RELEASE_DSYM="target/release/ck-aft-release.dSYM"
    rm -rf "$RELEASE_DSYM"
    dsymutil target/release/aft -o "$RELEASE_DSYM"
    if [[ -d "$RELEASE_DSYM" ]]; then
      IMAGE_UUID="$(dwarfdump --uuid "$CACHE_DIR/$TAG/aft" | awk 'NR == 1 { gsub(/-/, "", $2); print toupper($2) }')"
      DSYM_UUID="$(dwarfdump --uuid "$RELEASE_DSYM" | awk 'NR == 1 { gsub(/-/, "", $2); print toupper($2) }')"
      if [[ -z "$IMAGE_UUID" || -z "$DSYM_UUID" || "$IMAGE_UUID" != "$DSYM_UUID" ]]; then
        echo "Error: release dSYM mismatch: image UUID ${IMAGE_UUID:-missing}, dSYM UUID ${DSYM_UUID:-missing}" >&2
        exit 1
      fi
      DSYM_ROOT="$HOME/.local/share/cortexkit/aft/dsym"
      DSYM_DEST="$DSYM_ROOT/$DSYM_UUID"
      mkdir -p "$DSYM_ROOT"
      DSYM_TMP="$(mktemp -d "$DSYM_ROOT/.${DSYM_UUID}.tmp.XXXXXX")"
      ditto "$RELEASE_DSYM" "$DSYM_TMP/aft.dSYM"
      rm -rf "$DSYM_DEST"
      mv "$DSYM_TMP" "$DSYM_DEST"
      echo "  dSYM store -> $DSYM_DEST/aft.dSYM (UUID $DSYM_UUID)"

      # Keep the preswap copy for the existing rollback evidence bundle.

      PRESWAP_DIR="${HOME}/.local/share/cortexkit/aft/preswap-evidence"
      BIN_SHA="$(shasum -a 256 "$CACHE_DIR/$TAG/aft" | awk '{print $1}' | cut -c1-8)"
      mkdir -p "$PRESWAP_DIR"
      ditto "$RELEASE_DSYM" "$PRESWAP_DIR/aft-${BIN_SHA}.dSYM"
      echo "  dSYM -> $PRESWAP_DIR/aft-${BIN_SHA}.dSYM"
    fi
  fi
  echo "  Updated $CACHE_DIR/$TAG/aft"
fi

# Queue admission, exact final main push evidence, then tag creation/publication.
push_release
