#!/usr/bin/env bash
# Install Ubuntu packages on a GitHub machine: apt-install.sh <package>...
# A package mirror sometimes accepts the connection and then sends nothing. apt
# waits for that without an end, so each attempt has a limit and is repeated.
# The pause also helps when a mirror is being synchronized and answers with files
# that don't fit its index yet.
set -uo pipefail
[ $# -gt 0 ] || { echo "usage: apt-install.sh <package>..." >&2; exit 2; }
options=(-o Acquire::Retries=3 -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 -o DPkg::Lock::Timeout=60)
for attempt in 1 2 3; do
  if sudo timeout --kill-after=10 90 apt-get update -qq "${options[@]}" &&
    sudo DEBIAN_FRONTEND=noninteractive timeout --kill-after=10 180 \
      apt-get install -y --no-install-recommends "${options[@]}" "$@"; then
    exit 0
  fi
  # A stopped installation can leave half-configured packages behind.
  sudo dpkg --configure -a || true
  echo "attempt $attempt to install $* failed" >&2
  sleep 30
done
exit 1
