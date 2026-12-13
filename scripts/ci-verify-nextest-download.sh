#!/usr/bin/env bash
set -euo pipefail

archive=$1
if [[ ! -f "$archive" || ! -f "$archive.size" ]]; then
  printf 'Missing archive or producer size record: %s\n' "$archive" >&2
  exit 1
fi

expected=$(<"$archive.size")
if [[ ! "$expected" =~ ^[1-9][0-9]*$ ]]; then
  printf 'Invalid producer size record: %s.size\n' "$archive" >&2
  exit 1
fi
if [[ "$RUNNER_OS" == macOS ]]; then
  actual=$(stat -f %z "$archive")
else
  actual=$(stat -c %s -- "$archive")
fi
if [[ "$actual" != "$expected" ]]; then
  printf 'Archive size mismatch: %s (expected %s bytes, got %s)\n' "$archive" "$expected" "$actual" >&2
  exit 1
fi

zstd --test -- "$archive"
