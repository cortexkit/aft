#!/usr/bin/env bash
# Real SSH authentication with the in-memory fake vault, never a production key.
# Motor's nologin account proves authentication only. --vm proves shell/git/scp
# sessions as a throwaway user on a root VM marked /etc/aft-disposable-vm.
# --bundle runs only on Motor and packages this script with the lib-test binary.
set -euo pipefail
test_name=local_secret::ssh_sources::tests::vault_signed_sshd_login_and_nested_ssh_targets
if [[ "${1:-}" == --vm ]]; then
  if [[ "$(uname -s)" != Linux || "$(id -u)" != 0 || ! -f /etc/aft-disposable-vm || -n "${MOTOR_CALLER_WORKSPACE:-}" || -d /run/motor ]]; then
    echo 'Refused: --vm requires a marked disposable root Linux VM, never Motor or a workstation.' >&2
    exit 1
  fi
  binary="${2:-$PWD/proof-test}"
  [[ -x "$binary" && -x /usr/sbin/sshd ]] || { echo 'The bundle binary and a provisioned openssh-server are required.' >&2; exit 1; }
  user="aftssh$RANDOM$RANDOM"
  proof="$PWD/target/scratch/sshd-vm"
  home="$proof/$user"
  created=false
  cleanup() {
    if "$created"; then
      pkill -KILL -u "$user" 2>/dev/null || true
      /usr/sbin/userdel "$user" || true
      /usr/sbin/groupdel "$user" 2>/dev/null || true
    fi
    rm -rf "$home"
  }
  trap cleanup EXIT
  mkdir -p "$home"
  chmod 755 "$proof" "$home"
  /usr/sbin/useradd -M -U -d "$home" -s /bin/sh "$user"
  created=true
  python3 - "$user" <<'PY'
import secrets, subprocess, sys
subprocess.run(['/usr/sbin/chpasswd'], input=(sys.argv[1] + ':' + secrets.token_hex(32) + '\n').encode(), check=True)
PY
  chown "$user:$user" "$home"
  echo 'Running full SSH sessions as a throwaway user; cleanup removes its processes, account and home.'
  timeout 180 /usr/sbin/runuser -u "$user" -- /usr/bin/env \
    AFT_PROOF_SSHD=/usr/sbin/sshd AFT_SSH_FULL_SESSION_PROOF=1 \
    "AFT_SSH_PROOF_DIR=$home" "$binary" --exact "$test_name" --ignored --nocapture
  exit 0
fi
if [[ "$(uname -s)" != Linux || -z "${MOTOR_CALLER_WORKSPACE:-}" || ! -d /run/motor ]]; then
  echo 'Refused: the sshd proof runs only in a Linux Motor build-server job.' >&2
  exit 1
fi
proof="$PWD/target/scratch/sshd"
mkdir -p "$proof"
(while sleep 60; do echo 'sshd proof: compilation or bounded login scenarios still running'; done) &
heartbeat=$!
trap 'kill "$heartbeat" 2>/dev/null || true; wait "$heartbeat" 2>/dev/null || true' EXIT
if [[ "${1:-}" == --bundle ]]; then
  echo 'Building the ignored SSH proof bundle for a marked disposable root VM.'
  timeout 900 cargo test -p agent-file-tools --lib --no-run --message-format=json > "$proof/build.json"
  binary="$(python3 - "$proof/build.json" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    try:
        value = json.loads(line)
    except ValueError:
        continue
    if value.get('reason') == 'compiler-artifact' and value.get('target', {}).get('name') == 'aft' and value.get('profile', {}).get('test') and value.get('executable'):
        print(value['executable'])
PY
)"
  [[ -n "$binary" ]] || { echo 'No lib-test binary was built.' >&2; exit 1; }
  mkdir -p "$proof/bundle"
  cp "$binary" "$proof/bundle/proof-test"
  strip --strip-debug "$proof/bundle/proof-test"
  cp "$0" "$proof/bundle/local-secret-sshd-proof.sh"
  chmod 755 "$proof/bundle/proof-test" "$proof/bundle/local-secret-sshd-proof.sh"
  (cd "$proof/bundle"; sha256sum proof-test local-secret-sshd-proof.sh > SHA256SUMS)
  tar -czf "$proof/local-secret-sshd-proof-bundle.tar.gz" -C "$proof/bundle" proof-test local-secret-sshd-proof.sh SHA256SUMS
  sha256sum "$proof/local-secret-sshd-proof-bundle.tar.gz"
  echo 'On the marked VM, extract under a traversable directory such as /opt/aft-ssh-proof, verify SHA256SUMS, then run: bash local-secret-sshd-proof.sh --vm "$PWD/proof-test"'
  exit 0
fi
sshd=/usr/sbin/sshd
if [[ ! -x "$sshd" ]]; then
  echo 'Fetching and extracting openssh-server as the job user (no installation or sudo).'
  (
    cd "$proof"
    timeout 120 apt-get download openssh-server openssh-sftp-server
    for package in ./*.deb; do dpkg-deb -x "$package" extracted; done
  )
  sshd="$proof/extracted/usr/sbin/sshd"
fi
[[ -x "$sshd" ]] || { echo 'No sshd executable was extracted.' >&2; exit 1; }
echo 'Guard passed: disposable Linux build-server job; sshd proves authentication, not a nologin shell session.'
echo 'Compiling and running the one ignored real-sshd proof.'
export AFT_PROOF_SSHD="$sshd"
timeout 900 cargo test -p agent-file-tools --lib -- --exact "$test_name" --ignored --nocapture
