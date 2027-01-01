#!/usr/bin/env python3
"""Run the grammar CI libtest groups through Cargo or from the Intel Mac archive."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile


TARGET = "x86_64-apple-darwin"
ROOT = Path(__file__).resolve().parents[1]
LOADER_PACKAGES = ("agent-file-tools", "aft-engine", "aft-base", "aft-db", "aft-edit", "aft-index", "aft-tools")
LUAU_PACKAGES = ("agent-file-tools", "aft-engine", "aft-index", "aft-inspect", "aft-tools")
GROUPS = {
    "loader": (LOADER_PACKAGES, ("--lib",)),
    "publication": (LOADER_PACKAGES, ("--test", "integration")),
    "systemverilog": (("agent-file-tools",), ("--test", "integration")),
    "luau": (LUAU_PACKAGES, ("--lib",)),
}


def test_command(group):
    packages, selection = GROUPS[group]
    return ["cargo", "test", "--locked", "--features", "wasm-grammars,test-hooks",
            *(arg for package in packages for arg in ("-p", package)), *selection]


def cargo_executables(command):
    command = [*command, "--target", TARGET, "--message-format=json"]
    print("+", *command, flush=True)
    executables = []
    with subprocess.Popen(command, cwd=ROOT, stdout=subprocess.PIPE, text=True) as cargo:
        assert cargo.stdout is not None
        for line in cargo.stdout:
            message = json.loads(line)
            if message["reason"] == "compiler-message":
                print(message["message"]["rendered"] or "", file=sys.stderr, end="")
            elif message["reason"] == "compiler-artifact" and message["executable"]:
                executables.append(message)
        if cargo.wait():
            raise subprocess.CalledProcessError(cargo.returncode, command)
    return executables


def stage_group(stage, group):
    packages, selection = GROUPS[group]
    artifacts = cargo_executables([*test_command(group), "--no-run"])
    lib = selection == ("--lib",)
    expected = len(packages) if lib else 1
    tests = [artifact for artifact in artifacts if artifact["profile"]["test"]]
    if len(tests) != expected:
        raise SystemExit(f"{group}: expected {expected} test executables; Cargo reported {len(tests)}")

    # Cargo runs each test in its package directory, not in the workspace root.
    # Its normal AFT child binary can change with feature unification in the
    # next build, so copy it alongside the matching integration executable now.
    folder = stage / group
    folder.mkdir()
    entries = []
    for artifact in sorted(tests, key=lambda a: a["package_id"]):
        package = Path(artifact["manifest_path"]).parent.relative_to(ROOT)
        binary = Path(artifact["executable"])
        entries.append({"package": str(package), "binary": binary.name})
        shutil.copy2(binary, folder)
    if not lib:
        stage_aft(artifacts, folder)
    return entries


def stage_aft(artifacts, folder):
    programs = [a for a in artifacts if a["target"]["kind"] == ["bin"]
                and a["target"]["name"] == "aft" and not a["profile"]["test"]]
    if len(programs) != 1:
        raise SystemExit(f"expected one AFT program for {folder.name}, got {len(programs)}")
    shutil.copy2(programs[0]["executable"], folder / "aft")


def build(archive):
    with tempfile.TemporaryDirectory(prefix="grammar-intel-", dir=archive.parent) as temp:
        stage = Path(temp)
        tests = {group: stage_group(stage, group) for group in GROUPS}
        stage_aft(cargo_executables(["cargo", "build", "--locked", "--features", "wasm-grammars",
                                     "-p", "agent-file-tools", "--bin", "aft"]), stage)
        (stage / "manifest.json").write_text(json.dumps({"workspace": str(ROOT), "tests": tests}), encoding="utf-8")
        with tarfile.open(archive, "w:gz", compresslevel=1) as tar:
            for entry in sorted(stage.iterdir()):
                tar.add(entry, arcname=entry.name)
    print(f"Created {archive} ({archive.stat().st_size:,} bytes)", flush=True)


def test(group, filters):
    archive_dir = os.environ.get("AFT_GRAMMAR_ARTIFACT_DIR")
    if not archive_dir:
        subprocess.run([*test_command(group), "--", *filters], cwd=ROOT, check=True)
        return

    folder = Path(archive_dir).resolve()
    manifest = json.loads((folder / "manifest.json").read_text(encoding="utf-8"))
    # Runtime variables don't replace absolute paths captured by env! in unit
    # tests. Both hosted runners must check out the same commit at the same path.
    if manifest["workspace"] != str(ROOT):
        raise SystemExit(f"grammar tests were built in {manifest['workspace']}, not {ROOT}")
    tests = manifest["tests"][group]
    if not tests:
        raise SystemExit(f"no archived test executables for {group}")
    group_dir = folder / group
    env = os.environ.copy()
    if GROUPS[group][1] == ("--test", "integration"):
        env["AFT_TEST_AFT_BINARY"] = str(group_dir / "aft")

    for entry in tests:
        package = ROOT / entry["package"]
        binary = group_dir / entry["binary"]
        env["CARGO_MANIFEST_DIR"] = str(package)
        print(f"Running {binary} (in {package})", file=sys.stderr, flush=True)
        subprocess.run([binary, *filters], cwd=package, env=env, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("build").add_argument("archive", type=Path)
    suite = commands.add_parser("test")
    suite.add_argument("group", choices=GROUPS)
    suite.add_argument("filters", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command == "build":
        build(args.archive.resolve())
    else:
        test(args.group, args.filters)


if __name__ == "__main__":
    main()
