#!/usr/bin/env python3
"""Run timing-only tests not already selected by the conformance run."""

import argparse
import os
import re
import subprocess
import sys
import time


# rust-test-gate.sh already runs these integration filters with timing hooks.
CONFORMANCE = (
    "scope_revocation",
    "subc_bridge_bash_promote",
    "subc_bridge_bash_started_promotion",
    "subc_bridge_bash_late_promote",
    "subc_bridge_untrusted_bash_elicitation_ttl",
)
REST_CONFORMANCE = ("scope_end_kill", "tool_provider_conformance")


def cargo_test(suite: str, *, timing: bool = False) -> list[str]:
    args = [
        "cargo", "test", "--locked", "-p", "agent-file-tools", "--test", suite,
        "--features", "wasm-grammars,test-hooks",
    ]
    if timing:
        args.extend(["--features", "test-timing-hooks"])
    if target := os.environ.get("AFT_CI_TARGET_DIR"):
        args.extend(["--target-dir", target])
    return args


def inventory(command: list[str], *, ignored: bool = False) -> set[str]:
    args = [*command, "--", "--list", *(["--ignored"] if ignored else [])]
    print(f"==> {' '.join(args)}", flush=True)
    listing = subprocess.check_output(args, text=True)
    names = {line.removesuffix(": test") for line in listing.splitlines() if line.endswith(": test")}
    total = re.search(r"^(\d+) tests?, \d+ benchmarks?$", listing, re.MULTILINE)
    if not total or len(names) != int(total[1]):
        raise ValueError(f"Incomplete test inventory from {' '.join(args)}:\n{listing}")
    return names


def run_suite(suite: str, conformance: tuple[str, ...]) -> None:
    start = time.monotonic()
    normal = inventory(cargo_test(suite))
    if not normal:
        raise ValueError(f"Ordinary {suite} test inventory is empty")
    timing = cargo_test(suite, timing=True)
    added = inventory(timing) - normal
    if not added:
        raise ValueError(f"test-timing-hooks did not add any {suite} tests")
    ignored = inventory(timing, ignored=True)
    local = []
    print(f"==> {suite} tests enabled by test-timing-hooks ({len(added)}):", flush=True)
    for name in sorted(added):
        covered = name not in ignored and any(pattern in name for pattern in conformance)
        print(f"  {'conformance' if covered else 'this step'}: {name}", flush=True)
        if not covered:
            local.append(name)
    if not local:
        print(
            f"==> Conformance covers all timing-only {suite} tests "
            f"({(time.monotonic() - start) / 60:.2f} min)",
            flush=True,
        )
        return
    result = subprocess.run(
        [*timing, "--", "--exact", "--include-ignored", "--test-threads=1", *local],
        stdout=subprocess.PIPE,
        text=True,
    )
    print(result.stdout, end="", flush=True)
    result.check_returncode()
    if f"test result: ok. {len(local)} passed; 0 failed; 0 ignored;" not in result.stdout:
        raise ValueError(f"Expected all {len(local)} timing-only {suite} tests to pass")
    print(f"==> Timing-only {suite} gate passed in {(time.monotonic() - start) / 60:.2f} min")


def main(check_rest: bool = False) -> None:
    subprocess.run(["cargo", "--version"], check=True)
    run_suite("integration", CONFORMANCE)
    if check_rest:
        run_suite("rest", REST_CONFORMANCE)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-rest", action="store_true", help="also compare the Linux rest target")
    try:
        main(parser.parse_args().check_rest)
    except (ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
