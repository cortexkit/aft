#!/usr/bin/env python3
"""Run the commands on standard input, one per line, several at a time.

    python3 scripts/ci-run-parallel.py --jobs 4 <<'COMMANDS'
    python3 scripts/test-ci-rust-quality.py
    bash scripts/land-pr.test.sh
    COMMANDS

Every command runs, also after one has failed. The output of each is printed
whole when it ends, so parallel commands don't mix; on GitHub it is folded unless
the command failed. The exit status is 1 when any command failed. Commands start
in the given order, so list the longest first.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import subprocess
import sys
import time


def run(command: str) -> tuple[str, int, float, str]:
    started = time.monotonic()
    # bash, as in a workflow step. Nothing may read this script's own input.
    result = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", command], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return command, result.returncode, time.monotonic() - started, result.stdout.decode("utf-8", "replace")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--jobs", type=int, required=True)
    args = parser.parse_args()
    commands = [line.strip() for line in sys.stdin if line.strip()]
    if not commands or args.jobs < 1:
        parser.error("needs at least one command and one job")
    started = time.monotonic()
    failed = []
    with ThreadPoolExecutor(args.jobs) as pool:
        for future in as_completed([pool.submit(run, command) for command in commands]):
            command, status, seconds, output = future.result()
            if status == 0:
                print(f"::group::ok, {seconds:.0f} s: {command}\n{output.rstrip()}\n::endgroup::", flush=True)
            else:
                failed.append(command)
                print(f"FAILED with status {status} after {seconds:.0f} s: {command}\n{output.rstrip()}", flush=True)
    print(f"{len(commands) - len(failed)} of {len(commands)} commands passed in {time.monotonic() - started:.0f} s")
    for command in failed:
        print(f"::error::Failed: {command}")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
