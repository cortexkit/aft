#!/usr/bin/env bash
# Exercise scripts/release-ci-gate.sh offline: a throwaway git repository holds
# the commits and a stand-in origin/main, and a stub `gh` on PATH answers from
# canned GitHub JSON. The stub applies the gate's own --jq expressions with the
# real jq, so the filters the gate sends are what these cases exercise. Nothing
# here talks to GitHub or touches the real repository.
#
# Each case checks the exit code AND the reason, so a refusal for the wrong
# reason does not pass as the expected one.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE="$SCRIPT_DIR/release-ci-gate.sh"
mkdir -p "$SCRIPT_DIR/../target/scratch"
TMP_ROOT="$(mktemp -d "$SCRIPT_DIR/../target/scratch/release-ci-gate-test.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

command -v jq >/dev/null || { echo "release-ci-gate.test.sh: jq is required" >&2; exit 2; }

# A private HOME and no inherited GIT_CONFIG_* keep the developer's git config
# (signing, hooks) out of the fixture commits.
export HOME="$TMP_ROOT/home"
mkdir -p "$HOME"
unset GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
for i in 0 1 2 3 4 5 6 7 8 9; do
  unset "GIT_CONFIG_KEY_$i" "GIT_CONFIG_VALUE_$i"
done
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com

BIN_DIR="$TMP_ROOT/bin"
STATE="$TMP_ROOT/state"
mkdir -p "$BIN_DIR" "$STATE"

# Stub gh. `run list` answers from $STATE/runs.json, a run's jobs from
# $STATE/api-actions-runs-<id>-jobs.json, and the branch-protection API from
# $STATE/protection.json (absent = HTTP 403, which is what the release
# workflow's token gets). Each answer goes through the caller's --jq like real
# gh does. Every call is logged to $STATE/gh-calls.
cat > "$BIN_DIR/gh" <<'STUB'
#!/usr/bin/env bash
set -u
STATE="${RELEASE_GATE_TEST_STATE:?}"
printf '%s\n' "$*" >> "$STATE/gh-calls"
jq_arg="."
prev=""
for arg in "$@"; do
  [ "$prev" = "--jq" ] && jq_arg="$arg"
  prev="$arg"
done
answer() {
  [ -f "$1" ] || { echo "gh stub: no fixture $1" >&2; exit 1; }
  jq -r "$jq_arg" "$1"
}
case "${1:-} ${2:-}" in
  "run list")
    [ -f "$STATE/fail-run-list" ] && { echo "HTTP 502" >&2; exit 1; }
    answer "$STATE/runs.json"
    ;;
  api\ *)
    [ "$2" = --paginate ] && shift
    case "$2" in
      */protection/required_status_checks)
        [ -f "$STATE/protection.json" ] || { echo "HTTP 403: Resource not accessible by integration" >&2; exit 1; }
        answer "$STATE/protection.json"
        ;;
      # scripts/lib/train_result.py: one fixture file per address, without a query.
      repos/example/repo/*)
        file="${2#repos/example/repo/}"
        answer "$STATE/api-$(tr '/' '-' <<< "${file%%\?*}").json"
        ;;
      *) echo "gh stub: unhandled api $2" >&2; exit 1 ;;
    esac
    ;;
  *) echo "gh stub: unhandled: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN_DIR/gh"

# Fixture repository: base <- landed (origin/main) and base <- stray, where
# stray never reached main.
REPO_DIR="$TMP_ROOT/repo"
git init -q -b main "$REPO_DIR"
mkdir -p "$REPO_DIR/.github"
cat > "$REPO_DIR/.github/required-checks.txt" <<'LIST'
# Fixture list; comments and blank lines are ignored.
Unit / Unit tests (Linux)

E2E / E2E (Linux Docker)
Unit / Bash permission e2e (Windows)
LIST
git -C "$REPO_DIR" add .github/required-checks.txt
git -C "$REPO_DIR" commit -q -m base
git -C "$REPO_DIR" commit -q --allow-empty -m landed
LANDED="$(git -C "$REPO_DIR" rev-parse HEAD)"
git -C "$REPO_DIR" update-ref refs/remotes/origin/main "$LANDED"
git -C "$REPO_DIR" checkout -q -b side HEAD~1
git -C "$REPO_DIR" commit -q --allow-empty -m stray
STRAY="$(git -C "$REPO_DIR" rev-parse HEAD)"
git -C "$REPO_DIR" checkout -q main
OTHER_SHA="0123456789abcdef0123456789abcdef01234567"

checks=0
failures=0
LAST_OUT=""
LAST_RC=0

ok() { checks=$((checks + 1)); printf 'release-ci-gate.test.sh: ok - %s\n' "$1"; }
fail() {
  printf 'release-ci-gate.test.sh: FAIL - %s\n' "$1" >&2
  printf '%s\n' "$LAST_OUT" | sed 's/^/    | /' >&2
  failures=$((failures + 1))
}

reset_state() {
  rm -rf "$STATE"
  mkdir -p "$STATE"
  : > "$STATE/gh-calls"
}

# run <url-id> <sha> <branch> <event> <status> <conclusion> <attempt>
run_json() {
  printf '{"databaseId":%s,"headSha":"%s","headBranch":"%s","event":"%s","status":"%s","conclusion":"%s","attempt":%s,"url":"https://github.com/example/repo/actions/runs/%s"}' \
    "$1" "$2" "$3" "$4" "$5" "$6" "$7" "$1"
}

write_runs() { printf '[%s]\n' "$(IFS=,; printf '%s' "$*")" > "$STATE/runs.json"; }

# write_jobs <run-id> "name=conclusion" ...
write_jobs() {
  local id="$1"
  shift
  local items=() pair
  for pair in "$@"; do
    items+=("$(jq -cn --arg n "${pair%=*}" --arg c "${pair##*=}" '{name: $n, status: "completed", conclusion: $c}')")
  done
  printf '{"jobs":[%s]}\n' "$(IFS=,; printf '%s' "${items[*]}")" > "$STATE/api-actions-runs-$id-jobs.json"
}

# Every job a fixture run normally carries: the three listed required checks,
# a blocking job that is not required, and a continue-on-error job.
all_green_jobs() {
  write_jobs "$1" \
    "Unit / Unit tests (Linux)=success" \
    "E2E / E2E (Linux Docker)=success" \
    "Unit / Bash permission e2e (Windows)=success" \
    "Unit / Plugin e2e (pi, Linux)=success" \
    "Search quality binary (Linux x64)=success"
}

gate() {
  set +e
  LAST_OUT="$(cd "$REPO_DIR" && PATH="$BIN_DIR:$PATH" RELEASE_GATE_TEST_STATE="$STATE" \
    GITHUB_REPOSITORY=example/repo GITHUB_ACTIONS='' "$GATE" "$@" 2>&1)"
  LAST_RC=$?
  set -e
}

# expect <rc> <needle> <case name>
expect() {
  if [ "$LAST_RC" -ne "$1" ]; then
    fail "$3: expected exit $1, got $LAST_RC"
  elif [[ "$LAST_OUT" != *"$2"* ]]; then
    fail "$3: output did not mention '$2'"
  else
    ok "$3"
  fi
}

# --- green run --------------------------------------------------------------
reset_state
write_runs "$(run_json 101 "$LANDED" main push completed success 1)"
all_green_jobs 101
gate "$LANDED"
expect 0 "OK: https://github.com/example/repo/actions/runs/101 (branch main, attempt 1) is green with all 3 required checks success" \
  "green main push run is releasable"
expect 0 "required checks: 3 from .github/required-checks.txt" "unreadable protection falls back to the committed list"

# An annotated tag resolves to the commit it points at.
git -C "$REPO_DIR" -c tag.gpgsign=false tag -a v1.0.0 -m release "$LANDED"
gate v1.0.0
expect 0 "commit $LANDED (v1.0.0)" "annotated tag is peeled to its commit"

# --- red run ----------------------------------------------------------------
# Every required job passed, but a blocking job that is not required failed,
# so the run concluded failure. Only the run conclusion can refuse this.
reset_state
write_runs "$(run_json 102 "$LANDED" main push completed failure 1)"
write_jobs 102 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=success" \
  "Unit / Bash permission e2e (Windows)=success" \
  "Unit / Plugin e2e (pi, Linux)=failure"
gate "$LANDED"
expect 1 "no green tests.yml run for $LANDED: https://github.com/example/repo/actions/runs/102 on main is completed/failure" \
  "red run is refused"

# --- rerun green ------------------------------------------------------------
# GitHub reports the latest attempt; attempt 2 of a once-red run is green.
reset_state
write_runs "$(run_json 103 "$LANDED" main push completed success 2)"
all_green_jobs 103
gate "$LANDED"
expect 0 "runs/103 (branch main, attempt 2) is green" "run rerun to green is releasable"

# A green train candidate cannot replace cancelled final-main-SHA evidence.
reset_state
write_runs "$(run_json 105 "$LANDED" main push completed cancelled 1)" \
  "$(run_json 104 "$LANDED" train/release-1.0.0 push completed success 1)"
all_green_jobs 104
gate "$LANDED"
expect 1 "no green tests.yml run for $LANDED" "green train run cannot replace cancelled main evidence"

# Queue evidence is accepted only for the exact tagged SHA, with all required
# jobs green; the main-push path remains supported.
reset_state
write_runs "$(run_json 120 "$LANDED" gh-readonly-queue/main/pr-7 merge_group completed success 1)"
all_green_jobs 120
gate "$LANDED" --queue-only
expect 0 "runs/120" "matching queue SHA with every required job is releasable"
gate "$LANDED"
expect 0 "runs/120" "publication also accepts exact-SHA queue evidence"

reset_state
write_runs "$(run_json 121 "$OTHER_SHA" gh-readonly-queue/main/pr-7 merge_group completed success 1)"
all_green_jobs 121
gate "$LANDED" --queue-only
expect 1 "no tests.yml run" "queue run of another SHA is refused"

reset_state
write_runs "$(run_json 122 "$LANDED" gh-readonly-queue/main/pr-7 merge_group completed success 1)"
write_jobs 122 "Unit / Unit tests (Linux)=success"
gate "$LANDED" --queue-only
expect 1 "missing from the run" "queue run missing a required context is refused"
write_jobs 122 "Unit / Unit tests (Linux)=failure" "E2E / E2E (Linux Docker)=success" "Unit / Bash permission e2e (Windows)=success"
gate "$LANDED" --queue-only
expect 1 "failure" "queue run with a red required context is refused"

# --- wrong sha --------------------------------------------------------------
# A response carrying another commit's green run must not count, even if the
# server ignored the commit filter.
reset_state
write_runs "$(run_json 106 "$OTHER_SHA" main push completed success 1)"
all_green_jobs 106
gate "$LANDED"
expect 1 "no tests.yml run for $LANDED was started by a push to main" "another commit's green run is refused"

# --- missing run ------------------------------------------------------------
reset_state
write_runs
gate "$LANDED"
expect 1 "no tests.yml run for $LANDED was started by a push to main" "commit without any run is refused"

# Runs from other triggers or branches do not count.
reset_state
write_runs "$(run_json 107 "$LANDED" main workflow_dispatch completed success 1)" \
  "$(run_json 108 "$LANDED" feature/x push completed success 1)"
all_green_jobs 107
all_green_jobs 108
gate "$LANDED"
expect 1 "no tests.yml run for $LANDED was started by a push to main" "dispatch and non-main branch runs are refused"

# A run still in progress is not green.
reset_state
write_runs "$(run_json 109 "$LANDED" main push in_progress "" 1)"
gate "$LANDED"
expect 1 "runs/109 on main is in_progress/none" "unfinished run is refused"

# --- cancelled required job -------------------------------------------------
# The run concluded success, but a required job did not succeed (a
# continue-on-error job reports its own conclusion inside a green run).
reset_state
write_runs "$(run_json 110 "$LANDED" main push completed success 1)"
write_jobs 110 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=cancelled" \
  "Unit / Bash permission e2e (Windows)=failure"
gate "$LANDED"
expect 1 "runs/110 (branch main, attempt 1): 'E2E / E2E (Linux Docker)' cancelled; 'Unit / Bash permission e2e (Windows)' failure" \
  "cancelled and failed required jobs are refused by name"

# A required check that is not a job of the run is refused too.
reset_state
write_runs "$(run_json 111 "$LANDED" main push completed success 1)"
write_jobs 111 \
  "Unit / Unit tests (Linux)=success" \
  "Unit / Bash permission e2e (Windows)=success"
gate "$LANDED"
expect 1 "'E2E / E2E (Linux Docker)' missing from the run" "required job absent from the run is refused"

# --- checks that main skipped because a train tested the same files ----------
# main's tree equals the train's here. The comparison itself is tested in
# scripts/lib/test_train_result.py.
write_train() { # <run id> <"name=conclusion"> ...
  local id="$1"
  shift
  printf '{"tree":{"sha":"same"}}\n' | tee "$STATE/api-git-commits-$LANDED.json" > "$STATE/api-git-commits-$OTHER_SHA.json"
  jq -n --argjson id "$id" --arg sha "$OTHER_SHA" '{workflow_runs: [{id: $id, head_sha: $sha,
    head_branch: "train/post1", event: "push", status: "completed", conclusion: "success",
    path: ".github/workflows/tests.yml", head_repository: {full_name: "example/repo"},
    updated_at: "2026-01-01T00:00:00Z", html_url: "https://github.com/example/repo/actions/runs/\($id)"}]}' \
    > "$STATE/api-actions-workflows-tests.yml-runs.json"
  write_jobs "$id" "$@"
}

reset_state
write_runs "$(run_json 130 "$LANDED" main push completed success 1)"
write_jobs 130 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=skipped" \
  "Unit / Bash permission e2e (Windows)=skipped"
write_train 131 "E2E / E2E (Linux Docker)=success" "Unit / Bash permission e2e (Windows)=success"
gate "$LANDED"
expect 0 "skipped 2 of 3 required checks; they succeeded on the same files in https://github.com/example/repo/actions/runs/131" \
  "checks skipped on main count when the train passed them"

write_runs "$(run_json 130 "$LANDED" gh-readonly-queue/main/pr-7 merge_group completed success 1)"
gate "$LANDED" --queue-only
expect 1 "'E2E / E2E (Linux Docker)' skipped" "a queue run cannot borrow passing checks from a train"
write_runs "$(run_json 130 "$LANDED" main push completed success 1)"

# The run on main is green, but the train's own job was red (continue-on-error).
write_train 131 "E2E / E2E (Linux Docker)=success" "Unit / Bash permission e2e (Windows)=failure"
gate "$LANDED"
expect 1 "2 required checks were skipped, and no green train run proves them for the same files" \
  "skipped checks are refused when the train did not pass them"

reset_state
write_runs "$(run_json 132 "$LANDED" main push completed success 1)"
write_jobs 132 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=skipped" \
  "Unit / Bash permission e2e (Windows)=success"
gate "$LANDED"
expect 1 "1 required checks were skipped" "skipped checks without a readable train run are refused"

# --- sha not on main --------------------------------------------------------
reset_state
write_runs "$(run_json 112 "$STRAY" train/stray push completed success 1)"
all_green_jobs 112
gate "$STRAY"
expect 1 "commit $STRAY is not on main" "commit not on main is refused"
if [ -s "$STATE/gh-calls" ]; then
  fail "commit not on main: gh was queried before the ancestry refusal"
else
  ok "commit not on main is refused before any gh query"
fi

# --- required set sources ---------------------------------------------------
# Readable protection counts beside the list: here it requires a job the list
# does not name, and that job failed.
reset_state
write_runs "$(run_json 113 "$LANDED" main push completed success 1)"
write_jobs 113 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=success" \
  "Unit / Bash permission e2e (Windows)=success" \
  "Unit / Release storm (Linux)=failure"
printf '{"contexts":["Unit / Unit tests (Linux)","E2E / E2E (Linux Docker)","Unit / Bash permission e2e (Windows)","Unit / Release storm (Linux)"]}\n' \
  > "$STATE/protection.json"
gate "$LANDED"
expect 1 "'Unit / Release storm (Linux)' failure" "readable branch protection supplies the required set"
expect 1 "warning: .github/required-checks.txt lacks checks that branch protection requires" "a required check that the committed list lacks is reported"
expect 1 "release-ci-gate:   Unit / Release storm (Linux)" "the report names the missing check"

# The list may name more than protection, and those checks count, too.
reset_state
write_runs "$(run_json 118 "$LANDED" main push completed success 1)"
write_jobs 118 \
  "Unit / Unit tests (Linux)=success" \
  "E2E / E2E (Linux Docker)=success" \
  "Unit / Bash permission e2e (Windows)=failure"
printf '{"contexts":["Unit / Unit tests (Linux)","E2E / E2E (Linux Docker)"]}\n' \
  > "$STATE/protection.json"
gate "$LANDED"
expect 1 "'Unit / Bash permission e2e (Windows)' failure" "a check that only the committed list names must be green as well"
if [[ "$LAST_OUT" == *"warning: .github/required-checks.txt"* ]]; then
  fail "a longer committed list is no reason for a warning"
else
  ok "a longer committed list is no reason for a warning"
fi

# No readable protection and no list: fail closed.
reset_state
write_runs "$(run_json 114 "$LANDED" main push completed success 1)"
all_green_jobs 114
mv "$REPO_DIR/.github/required-checks.txt" "$TMP_ROOT/required-checks.txt"
gate "$LANDED"
mv "$TMP_ROOT/required-checks.txt" "$REPO_DIR/.github/required-checks.txt"
expect 1 "no required checks known" "missing required set fails closed"

# A failing runs query fails closed.
reset_state
touch "$STATE/fail-run-list"
gate "$LANDED"
expect 1 "could not list tests.yml runs for $LANDED" "unreadable run list fails closed"

if [ "$failures" -ne 0 ]; then
  printf 'release-ci-gate.test.sh: %s check(s) failed\n' "$failures" >&2
  exit 1
fi
echo "release-ci-gate.test.sh: passed ($checks checks)"
