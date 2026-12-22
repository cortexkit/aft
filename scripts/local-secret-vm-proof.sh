#!/usr/bin/env bash
# Build a production AFT and run separate test-only proofs on a fresh Ubuntu VM.
set -euo pipefail

if [[ "$(uname -s)" != Linux || "$(id -u)" != 0 || ! -f /etc/aft-disposable-vm || -d /run/motor || -n "${MOTOR_CALLER_WORKSPACE+x}" ]]; then
  echo 'Refused: use a root SSH session on a marked disposable Ubuntu VM, not a build server.' >&2
  exit 2
fi
for command in cargo rustc git python3 timeout; do
  command -v "$command" >/dev/null || { printf 'Missing prerequisite: %s\n' "$command" >&2; exit 2; }
done
for executable in /usr/bin/sudo /usr/sbin/sshd /usr/sbin/runuser; do
  [[ -x "$executable" ]] || { printf 'Missing prerequisite: %s\n' "$executable" >&2; exit 2; }
done
if ! awk '/^NoNewPrivs:/ { ok = ($2 == 0) } END { exit !ok }' /proc/self/status; then
  echo 'Refused: NoNewPrivs prevents the real sudo test from testing elevation.' >&2
  exit 2
fi
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"
git log -1 --format='Proof checkout: %H %s'
rustc --version
cargo --version

scratch=$(mktemp -d /opt/aft-local-proof.XXXXXXXX)
chmod 755 "$scratch"
user=
cleanup() {
  if [[ -n "$user" ]]; then
    pkill -KILL -u "$user" 2>/dev/null || true
    /usr/sbin/userdel "$user" || true
    /usr/sbin/groupdel "$user" 2>/dev/null || true
  fi
  rm -rf -- "$scratch"
}
trap cleanup EXIT
mkdir -p "$repo/target/scratch" /run/sshd

printf '\n=== Production release (no vault fake or test hooks) ===\n'
bash scripts/check-secret-test-fake.sh
export CARGO_TARGET_DIR="$repo/target"
cargo build --locked --release --features wasm-grammars -p agent-file-tools --bin aft
"$CARGO_TARGET_DIR/release/aft" --version

printf '\n=== Separate ignored proof test binary ===\n'
export CARGO_PROFILE_TEST_DEBUG=0
build_log="$repo/target/scratch/local-secret-vm-build.json"
cargo test --locked -p aft-shell -p aft-subc --lib --no-run --message-format=json > "$build_log"
proof_binary() {
  python3 - "$build_log" "$1" <<'PY'
import json
import sys

with open(sys.argv[1]) as log:
    binaries = {row['executable'] for row in map(json.loads, log)
                if row.get('reason') == 'compiler-artifact'
                and row['target']['kind'] == ['lib'] and row['target']['name'] == sys.argv[2]
                and row['profile']['test'] and row.get('executable')}
if len(binaries) != 1:
    sys.exit('Expected exactly one libtest executable for ' + sys.argv[2])
print(binaries.pop())
PY
}
shell_proof="$scratch/shell-proof-test"
daemon_proof="$scratch/daemon-proof-test"
install -m 0755 "$(proof_binary aft_shell)" "$shell_proof"
install -m 0755 "$(proof_binary aft_subc)" "$daemon_proof"
run_proof_case() {
  local label=$1
  shift
  "$@" 2>&1 | tee "$scratch/$label.log"
  if ! grep -Eq '^test result: ok\. 1 passed; 0 failed;' "$scratch/$label.log"; then
    printf 'Expected exactly one passing test for %s\n' "$label" >&2
    return 1
  fi
}

printf '\n=== Real sudo ===\n'
mkdir -p "$scratch/target/scratch/local-secret-real-sudo"
install -m 0755 "$shell_proof" "$scratch/target/scratch/local-secret-real-sudo/proof-test"
(cd "$scratch" && run_proof_case sudo timeout --kill-after=10s 180s bash "$repo/scripts/local-secret-real-sudo.sh" --root)

printf '\n=== Real SSH sessions ===\n'
(cd "$scratch" && run_proof_case sshd bash "$repo/scripts/local-secret-sshd-proof.sh" --vm "$daemon_proof")

printf '\n=== Real Git HTTPS clone and push ===\n'
candidate="aftgit$RANDOM$RANDOM"
home="$scratch/git-home"
/usr/sbin/useradd -M -U -d "$home" -s /bin/sh "$candidate"
user="$candidate"
install -d -m 0700 -o "$user" -g "$user" "$home"
install -m 0755 "$daemon_proof" "$home/proof-test"
# Cargo normally supplies the crate path. The copied test binary only needs
# the relative scratch layout, not access to the root user's source tree.
proof_checkout="$home/checkout"
install -d -m 0700 -o "$user" -g "$user" \
  "$proof_checkout" "$proof_checkout/crates" "$proof_checkout/crates/aft-subc" \
  "$proof_checkout/target" "$proof_checkout/target/scratch"
# Run from the test user's home: the script's own directory is under root's
# private home, and the proof's `git http-backend` child fails to start when
# its inherited working directory can't be read.
(cd "$home" && run_proof_case git-https timeout --kill-after=10s 180s /usr/sbin/runuser -u "$user" -- /usr/bin/env \
  -i PATH=/usr/bin:/bin "HOME=$home" "AFT_GIT_HTTPS_PROOF_DIR=$home" \
  "CARGO_MANIFEST_DIR=$proof_checkout/crates/aft-subc" \
  "$home/proof-test" --exact local_secret::git_tests::git_vm_proof::real_git_https_clone_and_push_proof --ignored --nocapture)

printf '\nLocal-secret VM proofs passed (no live approval card).\n'
