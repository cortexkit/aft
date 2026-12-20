#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
mkdir -p "$root/target/scratch"
work="$(mktemp -d "$root/target/scratch/build-provenance.XXXXXX")"
trap 'rm -rf "$work"' EXIT
mkdir "$work/repo" "$work/outside"
cd "$work/repo"
git init -q
git config user.name test
git config user.email test@example.com
printf 'content\n' > tracked
printf '[package]\nversion = "1.0.0"\n' > Cargo.toml
git add tracked Cargo.toml
git commit -qm initial
sha="$(git rev-parse HEAD)"
GITHUB_ENV="$work/env" bash "$root/scripts/ci-build-provenance.sh"
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA"{print $2}' "$work/env")" = "$sha" ]
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA_ABSENCE_REASON"{print $2}' "$work/env")" = "" ]
# The release records provenance before the tag updates version files. The
# recorded commit remains the source even while the resulting tree is dirty.
printf 'version = "2.0.0"\n' >> Cargo.toml
[ -n "$(git status --porcelain)" ]
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA"{print $2}' "$work/env")" = "$sha" ]
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA_ABSENCE_REASON"{print $2}' "$work/env")" = "" ]
git checkout -- Cargo.toml
rm "$work/env"
printf 'changed\n' >> tracked
AFT_BUILD_GIT_SHA="$sha" GITHUB_ENV="$work/env" bash "$root/scripts/ci-build-provenance.sh"
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA"{print $2}' "$work/env")" = "$sha" ]
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA_ABSENCE_REASON"{print $2}' "$work/env")" = dirty_tree ]
rm "$work/env"
env -u AFT_BUILD_GIT_SHA GITHUB_ENV="$work/env" bash "$root/scripts/ci-build-provenance.sh"
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA"{print $2}' "$work/env")" = "" ]
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA_ABSENCE_REASON"{print $2}' "$work/env")" = dirty_tree ]
rm "$work/env"
# Prevent discovery of the worktree enclosing this scratch directory.
cd "$work/outside"
GIT_CEILING_DIRECTORIES="$root/target/scratch" GITHUB_ENV="$work/env" bash "$root/scripts/ci-build-provenance.sh"
[ "$(awk -F= '$1=="AFT_BUILD_GIT_SHA_ABSENCE_REASON"{print $2}' "$work/env")" = not_a_git_checkout ]
echo 'ci-build-provenance: 5 cases passed'
