#!/usr/bin/env python3
"""Prepare pinned public worktrees and reconstruct the sequence of refresh edits."""

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path


FIXTURES = {
    "jdk": (
        "openjdk/jdk", "6c48f4ed707bf0b15f9b6098de30db8aae6fa40f",
        "a9a271179d2a7952154b7509a999b100cc98b13c", "dfacda488bfbe2e11e8d607a6d08527710286982", 12,
        {13: ("test/jdk", ".java", "a05f9dea18ec812abad1dbe0084c0c58384a9076", "648c337bea5ec65908cab02eaf232243ccf2d4bf", "b1801ea57948d2df901f58f2015cc39479c3bd53db02a5f3cc04c5832eb6e1d6"),
         15: ("test/hotspot", ".java", "3cc630985d47be6ba4cf991698e999f17dbde203", "4fa4f15122213afea5cb25166c3b36a1c395b06c", "37ebb7d4a0ab68d268ead1f0d5ad1c7ea5bcd462f1361765f168b10317420ce8"),
         48: ("src/jdk.jlink", ".java", "6c48f4ed707bf0b15f9b6098de30db8aae6fa40f", "a9a271179d2a7952154b7509a999b100cc98b13c", "a528617a9411a255c9ab59cbef2222a1c05dd973431119a38d62632f7f7f1d07")},
    ),
    "spring": (
        "spring-projects/spring-framework", "fe00848be255db1455f0189d9ff28661f301be36",
        "abdcefb460fcbc1348ef04505a78381a2c69a643", "fe00848be255db1455f0189d9ff28661f301be36", 8,
        {13: ("spring-aspects", ".java", "fe00848be255db1455f0189d9ff28661f301be36", "abdcefb460fcbc1348ef04505a78381a2c69a643", "d937d16a8cb39cc066040701f8178af62b18d088a3156dcef96fb98a4cc02609"),
         48: ("spring-core-test", ".java", "fe00848be255db1455f0189d9ff28661f301be36", "5024bb72279188f1d0dcfe19e8abdd4bdb9887c8", "df361b0670d4ab80dbe1bcbcd7e059a3031e7a65a28b2642012a0748a55c33cf")},
    ),
    "dotnet": (
        "dotnet/runtime", "60629d14374c56f1cb51819049ad1fa529307f8d",
        "4822e3c3aa77eb82b2fb33c9321f923cf11ddde6", "5535e31a712343a63f5d7d796cd874e563e5ac14", 6,
        {15: ("src/libraries/System.Data.OleDb/src", ".cs", "175917c3f7a9f20b62b73d1eba08d54bc8c31cae", "e914183527c97c0e6778664c400999fd39bfb531", "5d8bfaf6ced712c006da61f2a5589e3a8ccb426c38a73599d45f98d35f3a6955"),
         48: ("src/libraries/System.Collections.Immutable/src", ".cs", "60629d14374c56f1cb51819049ad1fa529307f8d", "4822e3c3aa77eb82b2fb33c9321f923cf11ddde6", "5cea7f83cccf501b7ed3d2dc5efd15965dcce71487b9a1219267b8e21522c812")},
    ),
    "vscode": (
        "microsoft/vscode", "0958016b2af9f09bb4257e0df4a95e2f90590f9f",
        "c1d66b6e47c9da4c768ce7f216da14e7e4ac06ff", "0958016b2af9f09bb4257e0df4a95e2f90590f9f", 8,
        {13: ("src/vs/platform/agentHost", ".ts", "6449505fe188cd7a88145f61bd704bef703122b8", "37ad80f8e55f22ba618e1c8ffe530314a920b456", "da6147f45cd953bc182be6dd1f8c2aa4933e656e2eea85c9fbdd65736a621efd"),
         15: ("extensions/copilot/src/util", ".ts", "904c91479994eef7bda6f2f9debec910198be4dc", "1b6d7dbfeed6d593a5712889605b2516e951997f", "ecb4fbcda618668b9f51b0215d4aaea5094de3c5f130e9dd6bb5d13e31e18c1c"),
         48: ("src/vs/editor/test", ".ts", "0958016b2af9f09bb4257e0df4a95e2f90590f9f", "86405ea23e3937316009fc27c9361deee66ffbf5", "bab39e65a44ac31aecc668fa47a9797ad89067708676b9733a65b81365768172")},
    ),
}


def git(root, *args, data=None, check=True):
    result = subprocess.run(
        ["git", "-c", "core.quotePath=false", "-C", root, *args], input=data,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600,
    )
    if check and result.returncode:
        raise RuntimeError(f"git {args}: {result.stderr.decode(errors='replace')}")
    return result


def diff(root, source, target, *paths, flags=()):
    return git(root, "diff", "--no-ext-diff", "--no-renames", *flags, source, target, "--", *paths).stdout


def names(data):
    return data.decode().rstrip("\0").split("\0") if data else []


def apply_check(root, patch):
    return git(root, "apply", "--check", "-", data=patch, check=False).returncode == 0


SIGNATURE = re.compile(rb"^[-+]\s*(?:(?:public|private|internal|protected|static|abstract|async|final|sealed|override|export|default|virtual|synchronized)\s+)+[^=(]*\w\s*\(", re.M)


def reconstruct(root, n, recipe):
    module, extension, source, target, expected = recipe
    candidates = names(diff(root, source, target, module, flags=("--name-only", "--diff-filter=M", "-z")))
    paths = [path for path in candidates if path.endswith(extension) and (root / path).is_file()]
    signed = []
    applicable = []
    for path in paths:
        patch = diff(root, source, target, path)
        if apply_check(root, patch):
            applicable.append(path)
            if SIGNATURE.search(patch):
                signed.append(path)
    # Keep upstream order within each selection so the generated patch order is stable.
    selections = [applicable[:n], applicable[-n:], signed[:n], signed[-n:],
                  (signed + [path for path in applicable if path not in signed])[:n]]
    best = None
    for selected in selections:
        if len(selected) != n:
            continue
        for flags in ((), ("--binary",), ("--full-index",), ("--binary", "--full-index")):
            patch = diff(root, source, target, *selected, flags=flags)
            actual = hashlib.sha256(patch).hexdigest()
            if actual == expected:
                return patch, selected, actual, True
            if best is None or sum(path in signed for path in selected) > best[0]:
                best = (sum(path in signed for path in selected), patch, selected, actual)
    if best is None:
        raise ValueError(f"{module}: {len(applicable)} applicable {extension} files, wanted {n}")
    _, patch, selected, actual = best
    return patch, selected, actual, False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", choices=FIXTURES)
    parser.add_argument("output", type=Path)
    parser.add_argument("cases", nargs="*")
    args = parser.parse_args()
    project, baseline, start, end, threads, recipes = FIXTURES[args.project]
    cases = args.cases or [*map(str, recipes), "switch"]
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    root = out / "checkout"
    root.mkdir(exist_ok=True)
    git(root, "init", "-q")
    git(root, "remote", "add", "origin", f"https://github.com/{project}.git", check=False)
    pins = {baseline, start, end}
    for name in cases:
        if name != "switch":
            pins.update(recipes[int(name)][2:4])
    print(f"Fetching {project}: {len(pins)} pins", flush=True)
    git(root, "fetch", "-q", "--no-tags", "--depth=1", "origin", *sorted(pins))
    git(root, "checkout", "-q", "--detach", baseline)
    metadata = {"baseline": baseline, "switch_start": start, "switch_end": end, "threads": threads, "cases": {}}
    for name in cases:
        if name == "switch":
            changed = names(diff(root, start, end, flags=("--name-only", "-z")))
            metadata["cases"][name] = {"matched": True, "paths": len(changed)}
        else:
            patch, changed, actual, matched = reconstruct(root, int(name), recipes[int(name)])
            (out / f"{name}.patch").write_bytes(patch)
            metadata["cases"][name] = {"sha256": actual, "expected": recipes[int(name)][4], "matched": matched, "paths": len(changed)}
        (out / f"{name}.paths").write_bytes(b"\0".join(path.encode() for path in changed) + b"\0")
        print(f"{name}: {metadata['cases'][name]}", flush=True)
    (out / "fixtures.json").write_text(json.dumps(metadata, indent=2) + "\n")


if __name__ == "__main__":
    main()
