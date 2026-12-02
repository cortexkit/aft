#!/usr/bin/env bash
set -euo pipefail

real_bun=$(command -v bun)
"$real_bun" --version
script=.github/actions/bun-install-retry/install.mjs
mkdir -p target/scratch
test_dir=$(mktemp -d "$PWD/target/scratch/bun-install-retry.XXXXXX")
trap 'rm -rf "$test_dir"' EXIT

cat > "$test_dir/bun" <<'FAKE_BUN'
#!/usr/bin/env bash
set -eu
[[ "$#" == 2 && "$1" == install && "$2" == --frozen-lockfile ]]
if [[ "$BUN_TEST_CASE" == timeout ]]; then
  exec sleep 15
fi
if [[ ! -e "$BUN_TEST_COUNT" ]]; then
  : > "$BUN_TEST_COUNT"
  exit 23
fi
FAKE_BUN
chmod +x "$test_dir/bun"
export PATH="$test_dir:$PATH"
export BUN_TEST_COUNT="$test_dir/count"

status=0
timed_out=$(BUN_TEST_CASE=timeout AFT_TEST_BUN_INSTALL_TIMEOUT_MS=200 "$real_bun" "$script" 2>&1) || status=$?
printf '%s\nTimeout exit: %s\n' "$timed_out" "$status"
[[ $status == 1 ]]
for attempt in 1 2; do
  [[ "$timed_out" == *"(attempt $attempt/3) failed: timed out after 200 ms; retrying."* ]]
done
[[ "$timed_out" == *"(attempt 3/3) failed: timed out after 200 ms; no attempts remaining."* ]]

status=0
passed=$(BUN_TEST_CASE=pass "$real_bun" "$script" 2>&1) || status=$?
printf '%s\nPassing exit: %s\n' "$passed" "$status"
[[ $status == 0 ]]
[[ "$passed" == *"(attempt 1/3) failed: exit code 23; retrying."* ]]
[[ "$passed" == *"(attempt 2/3)"* && "$passed" != *"(attempt 3/3)"* ]]
printf '2 local bun install retry scenarios passed\n'
