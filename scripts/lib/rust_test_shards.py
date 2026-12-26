#!/usr/bin/env python3
"""Decide which Rust tests each CI shard runs, by measured time.

nextest's own `hash:K/N` split looks at names only, so several of the longest
tests can land in one shard, which then ends minutes after the others. Here the
tests listed in scripts/rust-test-seconds.json are dealt out longest first, each
to the shard with the least work so far. All other tests are spread by a hash of
their name, so a new or renamed test needs no entry in that file.

Every shard works this out for itself from the test list that the archive job
saved beside the archive. scripts/rust-test-inventory-proof.py then lists what
each shard would run and checks that every test is in exactly one of them.

    rust_test_shards.py config --suite unit --shard time:2/9 --output FILE LIST...
        writes .config/nextest.toml plus a filter with the shard's tests
    rust_test_shards.py measure linux=LOG windows=LOG ...
        rewrites the times from job logs of green shards (`gh run view --log`)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re


ROOT = Path(__file__).resolve().parents[2]
CONFIG = ROOT / ".config/nextest.toml"
SECONDS = ROOT / "scripts/rust-test-seconds.json"
PLATFORMS = {"Linux": "linux", "Darwin": "macos", "Windows": "windows"}
# Shorter tests even out by themselves.
WORTH_LISTING = 10.0
# Within a shard long tests start first; one that starts last runs on alone.
# Tests that .config/nextest.toml gives a priority keep that one.
PRIORITIES = ((100.0, 80), (30.0, 70), (WORTH_LISTING, 60))
RESULT = re.compile(r"\bPASS \[\s*([\d.]+)s\] (?:\(\s*\d+/\d+\) )?\S+ ([\w:]+)\s*$")
PLATFORM_FILTER = re.compile(r"^(\[\[profile\.\w+\.overrides\]\]\nplatform = '[^'\n]*'\ndefault-filter = )'([^'\n]*)'\n",
                             re.MULTILINE)
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def in_suite(suite: str, program: dict) -> bool:
    """Match the filters of scripts/rust-test-gate.sh for one test program."""
    if program["kind"] in ("lib", "bin"):
        return suite == "unit"
    if program["kind"] != "test" or program["binary-name"] == "watcher_integration":
        return False
    split = (os.environ.get("AFT_NEXTEST_SUBC_SPLIT_IN_UNIT_SHARDS") == "1"
             and program["package-name"] == "aft-subc" and program["binary-name"] in ("consent", "health_status"))
    return suite == ("unit" if split else "integration")


def suite_tests(suite: str, inventories: list[Path]) -> set[str]:
    """The names of one suite's tests, from `cargo nextest list -T json` files."""
    names = set()
    for inventory in inventories:
        for program in json.loads(inventory.read_text(encoding="utf-8"))["rust-suites"].values():
            if in_suite(suite, program):
                names.update(program["testcases"])
    if not names:
        raise ValueError(f"no {suite} tests in {', '.join(map(str, inventories))}")
    odd = sorted(name for name in names if not re.fullmatch(r"[\w:]+", name))
    if odd:
        raise ValueError(f"test name needs escaping in a nextest filter: {odd[0]!r}")
    return names


def measured(system: str | None = None) -> dict[str, float]:
    key = PLATFORMS[system or platform.system()]
    return {name: times[key] for name, times in json.loads(SECONDS.read_text(encoding="utf-8")).items()
            if key in times}


def split(names: set[str], count: int, seconds: dict[str, float]) -> list[set[str]]:
    shards: list[set[str]] = [set() for _ in range(count)]
    work = [0.0] * count
    for name in sorted(names & seconds.keys(), key=lambda name: (-seconds[name], name)):
        shard = work.index(min(work))
        shards[shard].add(name)
        work[shard] += seconds[name]
    for name in names - seconds.keys():
        shards[int.from_bytes(hashlib.sha256(name.encode()).digest()[:8], "big") % count].add(name)
    return shards


def any_of(names: set[str]) -> str:
    """A filter for exactly these names, nested in halves so that it stays shallow."""
    def join(terms: list[str]) -> str:
        if len(terms) == 1:
            return terms[0]
        middle = len(terms) // 2
        return f"({join(terms[:middle])}|{join(terms[middle:])})"
    return join([f"test(={name})" for name in sorted(names)])


def shard_config(names: set[str], seconds: dict[str, float], base: str) -> str:
    header = "[profile.gate]\n"
    chosen = any_of(names)
    # nextest puts the default filter of a matching platform in place of the
    # profile's, so the shard's tests have to stand in that one, too.
    text, platforms = PLATFORM_FILTER.subn(lambda found: f"{found[1]}'({chosen}) and ({found[2]})'\n", base)
    if base.count(header) != 1 or len(re.findall("^default-filter", base, re.MULTILINE)) != platforms:
        raise ValueError(".config/nextest.toml needs one [profile.gate] section, "
                         "and a default-filter only in an override right after its platform")
    text = text.replace(header, f"{header}default-filter = '{chosen}'\n")
    upper = float("inf")
    for at_least, priority in PRIORITIES:
        tests = {name for name in names if at_least <= seconds.get(name, 0.0) < upper}
        if tests:
            text += f"\n[[profile.default.overrides]]\nfilter = '{any_of(tests)}'\npriority = {priority}\n"
        upper = at_least
    return text


def write_config(suite: str, shard: int, count: int, inventories: list[Path], output: Path) -> int:
    """Write one shard's nextest configuration and return how many test names it has."""
    seconds = measured()
    names = split(suite_tests(suite, inventories), count, seconds)[shard - 1]
    if not names:
        raise ValueError(f"{suite} shard {shard} of {count} has no tests")
    output.write_text(shard_config(names, seconds, CONFIG.read_text(encoding="utf-8")), encoding="utf-8")
    return len(names)


def parse_shard(value: str) -> tuple[int, int]:
    found = re.fullmatch(r"time:([1-9]\d*)/([1-9]\d*)", value)
    if found is None or int(found[1]) > int(found[2]):
        raise ValueError(f"expected a shard such as time:2/9, got {value!r}")
    return int(found[1]), int(found[2])


def measure(logs: list[str]) -> dict[str, dict[str, float]]:
    """Mean seconds of each long test per platform; a name in two programs counts twice."""
    runs: dict[str, dict[str, list[float]]] = {}
    for item in logs:
        system, _, path = item.partition("=")
        if system not in PLATFORMS.values() or not path:
            raise ValueError(f"expected linux=LOG, macos=LOG or windows=LOG, got {item!r}")
        for line in Path(path).read_text(encoding="utf-8", errors="replace").splitlines():
            if found := RESULT.search(ANSI.sub("", line)):
                runs.setdefault(found[2], {}).setdefault(system, []).append(float(found[1]))
    means = {name: {system: round(sum(times) / len(times), 1) for system, times in sorted(systems.items())}
             for name, systems in runs.items()}
    long = {name: {system: value for system, value in systems.items() if value >= WORTH_LISTING}
            for name, systems in means.items()}
    return {name: systems for name, systems in sorted(long.items()) if systems}


def write_seconds(seconds: dict[str, dict[str, float]]) -> None:
    lines = ",\n".join(f"  {json.dumps(name)}: {json.dumps(times)}" for name, times in sorted(seconds.items()))
    SECONDS.write_text("{\n" + lines + "\n}\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    config = commands.add_parser("config")
    config.add_argument("--suite", choices=("unit", "integration"), required=True)
    config.add_argument("--shard", required=True)
    config.add_argument("--output", type=Path, required=True)
    config.add_argument("inventories", type=Path, nargs="+")
    commands.add_parser("measure").add_argument("logs", nargs="+")
    args = parser.parse_args()
    if args.command == "measure":
        write_seconds(measure(args.logs))
        return 0
    shard, count = parse_shard(args.shard)
    number = write_config(args.suite, shard, count, args.inventories, args.output)
    print(f"{args.suite} shard {shard} of {count}: {number} test names")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
