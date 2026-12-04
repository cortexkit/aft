#!/usr/bin/env bash
# Run in a disposable Linux job via bash runon: "linux,4c,16gb", or on a
# provisioned throwaway Linux measurement VM marked /etc/aft-disposable-vm.
# Motor is the remote job runner. AFT's own stdin delivery,
# kernel-identity checks and output capture run against the real system sudo.
# The test supplies an already-approved password; no phone or vault is involved.
# Never run on a workstation or a persistent server. The script changes sudo
# policy only inside the disposable job. macOS end-to-end proof remains manual.
set -euo pipefail

if [[ -n "${MOTOR_CALLER_WORKSPACE:-}" && -d /run/motor ]]; then
  echo 'Guard passed: Motor caller marker and /run/motor job directory are present.'
elif [[ -f /etc/aft-disposable-vm ]]; then
  echo 'Guard passed: provisioning marked this throwaway VM with /etc/aft-disposable-vm.'
else
  echo 'Refused: this proof requires a Motor job or a provisioned disposable VM marker.' >&2
  exit 1
fi
if [[ "$(uname -s)" != Linux ]]; then
  echo 'Refused: this disposable proof is Linux-only; macOS remains a manual check.' >&2
  exit 1
fi
echo 'Guard passed: Linux (macOS and Windows are not admitted).'

root="$(pwd)"
proof="$root/target/scratch/local-secret-real-sudo"
if [[ "${1:-}" != --root ]]; then
  if [[ "$(id -u)" != 0 ]] && ! /usr/bin/sudo -n /usr/bin/true; then
    echo 'Refused: the disposable job cannot create a throwaway user/sudoers entry as root.' >&2
    exit 1
  fi
  echo 'Guard passed: root setup capability is available in this disposable job.'
  mkdir -p "$proof"
  echo 'Building the one ignored real-sudo proof (ordinary suites never run it).'
  (while sleep 60; do echo 'real-sudo proof: lib-test compilation is still running'; done) &
  heartbeat=$!
  trap 'kill "$heartbeat" 2>/dev/null || true' EXIT
  cargo test -p agent-file-tools --lib --no-run --message-format=json > "$proof/build.json"
  kill "$heartbeat" 2>/dev/null || true
  wait "$heartbeat" 2>/dev/null || true
  trap - EXIT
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
  [[ -n "$binary" ]] || { echo 'No lib-test executable was built.' >&2; exit 1; }
  cp "$binary" "$proof/proof-test"
  chmod 755 "$proof" "$proof/proof-test"
  if [[ "$(id -u)" == 0 ]]; then
    exec bash "$0" --root
  fi
  exec /usr/bin/sudo -n /usr/bin/env "MOTOR_CALLER_WORKSPACE=${MOTOR_CALLER_WORKSPACE:-}" /bin/bash "$0" --root
fi

[[ "$(id -u)" == 0 ]] || { echo 'Refused: root setup requires root.' >&2; exit 1; }
echo 'Guard passed: setup is running as root in the Linux job VM.'
user="aftsudo$RANDOM$RANDOM"
sudoers="/etc/sudoers.d/$user"
created=false
cleanup() {
  rm -f "$sudoers"
  if "$created"; then /usr/sbin/userdel "$user" || true; fi
  rm -f "$proof/password"
}
trap cleanup EXIT
/usr/sbin/useradd -M -d "$proof" -s /bin/sh "$user"
created=true
python3 - "$user" "$proof/password" <<'PY'
import os, pwd, secrets, subprocess, sys
user, path = sys.argv[1:]
password = secrets.token_hex(24)
subprocess.run(['/usr/sbin/chpasswd'], input=(user + ':' + password + '\n').encode(), check=True)
with open(path, 'wb') as stream:
    stream.write(password.encode())
entry = pwd.getpwnam(user)
os.chown(path, entry.pw_uid, entry.pw_gid)
os.chmod(path, 0o600)
PY
cat > "$proof/post-auth-marker.py" <<'PY'
import os
os.write(2, os.environ['SUDO_PROMPT'].encode())
os.write(1, b'root command printed the marker\n')
PY
chmod 755 "$proof/post-auth-marker.py"
cat > "$sudoers" <<EOF
Defaults:$user timestamp_timeout=0,passwd_tries=2,lecture=always
Defaults:$user env_keep += "SUDO_PROMPT"
Cmnd_Alias AFT_SECRET_TTY = /usr/bin/printf aft-requiretty
Defaults!AFT_SECRET_TTY requiretty
$user ALL=(ALL) PASSWD: ALL
$user ALL=(ALL) NOPASSWD: /usr/bin/printf aft-nopass, /usr/bin/python3 $proof/post-auth-marker.py
EOF
chmod 440 "$sudoers"
/usr/sbin/visudo -cf "$sudoers"
chown "$user:$user" "$proof"
echo 'Running six real-sudo cases as a disposable user. No sudo timestamp invalidation command is used.'
/usr/sbin/runuser -u "$user" -- /usr/bin/env \
  "MOTOR_CALLER_WORKSPACE=${MOTOR_CALLER_WORKSPACE:-}" \
  "AFT_REAL_SUDO_PROOF_DIR=$proof" \
  "$proof/proof-test" \
  --exact local_secret::sudo::real_sudo_proof::real_sudo_stdin_proof --ignored --nocapture
