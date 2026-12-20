#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
source "$root/scripts/lib/card-declaration.sh"
mkdir -p "$root/target/scratch"
work="$(mktemp -d "$root/target/scratch/card-declaration.XXXXXX")"
trap 'rm -rf "$work"' EXIT
sha=0123456789abcdef0123456789abcdef01234567
hash=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
stamp=2026-01-02T03:04:05Z
card=ck-aft.0123456789abcdef
printf '#!/bin/sh\nprintf '\''%%s\\n'\'' '\''{"provenance":{"build_git_sha":"%s"}}'\''\n' "$sha" > "$work/$card"
chmod +x "$work/$card"
revision="$(ck_aft_card_revision "$work/$card")"
[ "$revision" = "$sha" ]
ck_aft_declare_card "$work" "$card" "$hash" "$revision" "$stamp"
read -r declared_hash declared_card declared_stamp < "$work/ck-aft.current"
[ "$declared_hash" = "$hash" ] && [ "$declared_card" = "$card" ] && [ "$declared_stamp" = "$stamp" ]
[ "$(awk -F= '$1=="stage"{print $2}' "$work/aft.current")" = "$work/$card" ]
[ "$(awk -F= '$1=="revision"{print $2}' "$work/aft.current")" = "$sha" ]
printf '#!/bin/sh\necho '\''{"provenance":{"build_git_sha_absence_reason":"unknown"}}'\''\n' > "$work/$card"
[ -z "$(ck_aft_card_revision "$work/$card")" ]
ck_aft_declare_card "$work" "$card" "$hash" "" "$stamp"
[ ! -e "$work/aft.current" ] && [ -f "$work/ck-aft.current" ]
printf '#!/bin/sh\necho not-json\n' > "$work/$card"
[ -z "$(ck_aft_card_revision "$work/$card")" ]
echo 'card-declaration: 3 cases passed'
