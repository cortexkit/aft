#!/usr/bin/env python3
"""Restore Cargo's workspace freshness inputs and verify the archive build."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import time


OLD_TIME = 946684800  # 2000-01-01 UTC, not the timestamp of any Git commit.
SHA = re.compile(r"[0-9a-f]{40}")
UNIT_HASH = r"[0-9a-f]{16}"
FINGERPRINT = re.compile(rf"(.+)-({UNIT_HASH})")
BUILD_PATH_HASH = re.compile(rf"(?:^|[/\\])build[/\\][^/\\]+[/\\]({UNIT_HASH})[/\\]")
STAMP = ".aft-ci-cache-commit"


def command(*args):
    return subprocess.check_output(args)


def checkout_commit():
    return command("git", "rev-parse", "HEAD").decode().strip()


def git_paths(*args):
    return {Path(os.fsdecode(path)) for path in command("git", *args).split(b"\0") if path}


def workspace_packages():
    metadata = json.loads(command("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))
    root = Path.cwd()
    return {
        Path(pkg["manifest_path"]).parent.relative_to(root): pkg
        for pkg in metadata["packages"] if pkg["id"] in metadata["workspace_members"]
    }


def changed_packages(changed, packages):
    names = set()
    for path in changed:
        owner = next((packages[p] for p in path.parents if p in packages), None)
        # Cargo checks the restored mtimes of compiler inputs and paths watched
        # by build scripts. Only purge fingerprints we can assign to a crate.
        if owner is not None:
            names.add(owner["name"])
    return names


def restore_mtimes(tracked, changed):
    # Set a link's own time where the platform can (Linux, macOS). Windows
    # Python can't, so there the target's time is set and a link to a missing
    # target is left alone; Cargo only reads the times of files it compiles.
    link_safe = os.utime in os.supports_follow_symlinks

    def touch(path, stamp):
        if link_safe:
            os.utime(path, (stamp, stamp), follow_symlinks=False)
        elif os.path.exists(path):
            os.utime(path, (stamp, stamp))

    for path in sorted(tracked):
        touch(path, OLD_TIME)
    # Cargo build scripts can watch directories. Touch their ancestors on both
    # sides of a rename, including the nearest surviving parent of a deletion.
    directories = {parent for path in tracked | changed for parent in path.parents if parent.is_dir()}
    dirty_directories = {parent for path in changed for parent in path.parents}
    now = time.time()
    for directory in directories:
        touch(directory, now if directory in dirty_directories else OLD_TIME)
    for path in tracked & changed:
        touch(path, now)


def fingerprints(target):
    for bucket in target.glob("**/.fingerprint"):
        for entry in bucket.iterdir():
            match = FINGERPRINT.fullmatch(entry.name)
            if match and entry.is_dir():
                yield match[1], match[2], entry
    # Cargo 1.100 moved fingerprints into each unit's build directory.
    for entry in target.glob("**/build/*/*/fingerprint"):
        unit = entry.parent
        if re.fullmatch(UNIT_HASH, unit.name) and entry.is_dir():
            yield unit.parent.name, unit.name, entry


def invalidate(target, names):
    # A cached unit that isn't selected in this build must not survive as fresh
    # after the next checkout resets today's changed files to the old timestamp.
    for name, _, entry in fingerprints(target):
        if name in names:
            shutil.rmtree(entry)


def restore(target, cache_key, lib_only=False):
    stamp = target / STAMP
    try:
        source = stamp.read_text(encoding="ascii").strip()
    except (OSError, UnicodeError):
        source = ""
    valid = SHA.fullmatch(source) and cache_key.endswith("-" + source)
    if valid and subprocess.run(["git", "cat-file", "-e", f"{source}^{{commit}}"],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
        # Shallow checkouts only need the cached commit's tree, not every ancestor.
        valid = subprocess.run(["git", "fetch", "--no-tags", "--depth=1", "origin", source]).returncode == 0
    if not valid:
        if target.exists():
            shutil.rmtree(target)
        print("Workspace cache miss or unknown provenance; building with a clean target")
        return {}

    tracked = git_paths("ls-files", "-z")
    changed = git_paths("diff", "--no-renames", "--name-only", "-z", source, "HEAD", "--")
    packages = workspace_packages() if changed else {}
    names = changed_packages(changed, packages)
    restore_mtimes(tracked, changed)
    if names:
        invalidate(target, names)
    print(f"Workspace cache from {source}: {len(changed)} changed paths, dirty packages: {', '.join(sorted(names)) or 'none'}")
    return {
        str(Path(pkg["manifest_path"])): {
            "name": pkg["name"],
            "required": any(t["test"] and (not lib_only or "lib" in t["kind"]) for t in pkg["targets"]),
        }
        for pkg in packages.values() if pkg["name"] in names
    }


def verify(lines, expected):
    observed = set()
    finished = False
    artifacts = 0
    fresh = 0
    for line in lines:
        message = json.loads(line)
        if message["reason"] == "build-finished":
            finished = message["success"] is True
        if message["reason"] != "compiler-artifact":
            continue
        artifacts += 1
        fresh += message["fresh"] is True
        manifest = str(Path(message["manifest_path"]))
        if manifest in expected:
            if message["fresh"] is not False:
                raise ValueError(f"Cargo reused a changed package: {expected[manifest]['name']}/{message['target']['name']}")
            observed.add(manifest)
    # A bin-only package with test=false can be absent, but if Cargo built it as
    # a dependency its compiler records must still show that it was not fresh.
    missing = {pkg["name"] for manifest, pkg in expected.items() if pkg["required"] and manifest not in observed}
    if not finished or not artifacts or missing:
        raise ValueError(f"Missing successful Cargo freshness evidence (unseen: {sorted(missing)})")
    print(f"Cargo freshness verified: {len(observed)} changed workspace packages recompiled; "
          f"{fresh}/{artifacts} total artifact records fresh")


def key(lane):
    settings = [lane, str(Path.cwd()), os.environ["RUNNER_OS"], os.environ["RUNNER_ARCH"]]
    # ImageOS names the runner image family. Its point release (ImageVersion)
    # is left out: GitHub serves several releases of one image at the same
    # time, so keying on it made Windows caches miss at random. The Rust
    # toolchain, which decides whether Cargo output is reusable, is hashed below.
    settings.extend(os.environ.get(var, "") for var in (
        "ImageOS", "CARGO_BUILD_TARGET", "CARGO_INCREMENTAL", "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS", "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG",
        "AFT_CACHE_FEATURES", "AFT_CACHE_PROFILE", "AFT_CACHE_BUILD_CONFIG",
    ))
    digest = hashlib.sha256(json.dumps(settings).encode())
    for args in (("rustc", "-vV"), ("cargo", "-V"), ("cargo", "nextest", "--version")):
        digest.update(command(*args))
    for path in ("Cargo.lock", "Cargo.toml", ".gitattributes", ".cargo/config.toml", ".cargo/config"):
        digest.update(path.encode())
        if Path(path).exists():
            digest.update(hashlib.sha256(Path(path).read_bytes()).digest())
    prefix = f"aft-workspace-v1-{lane}-{digest.hexdigest()}-"
    return prefix + checkout_commit(), prefix


def stamp(target, log):
    # Keep only units observed in this build eligible to be fresh on a later
    # restore. In particular, a dormant unit can depend on an external config
    # file, a fixture from another package, or an older dependency variant.
    hashes = set()
    for line in log:
        message = json.loads(line)
        paths = message.get("filenames", [])
        if message["reason"] == "build-script-executed":
            paths = [message["out_dir"]]
        for path in paths:
            hashes.update(re.findall(rf"-({UNIT_HASH})(?:[./\\]|$)", path))
            # Build-script artifacts and output dirs may carry the hash only
            # in their Cargo 1.100 unit directory, not in the filename.
            hashes.update(BUILD_PATH_HASH.findall(path))
    for _, unit_hash, entry in fingerprints(target):
        if unit_hash not in hashes:
            shutil.rmtree(entry)
    (target / STAMP).write_text(checkout_commit() + "\n", encoding="ascii")
    size = sum(path.stat().st_size for path in target.rglob("*") if path.is_file())
    print(f"Workspace cache target: {size:,} bytes before compression")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=("key", "restore", "verify", "stamp"))
    parser.add_argument("--lane")
    parser.add_argument("--target", type=Path, default=Path("target"))
    parser.add_argument("--log", type=Path)
    parser.add_argument("--lib-only", action="store_true")
    args = parser.parse_args()
    if args.phase == "key":
        exact, prefix = key(args.lane)
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print(f"key={exact}\nprefix={prefix}", file=output)
    elif args.phase == "restore":
        expected = restore(args.target, os.environ.get("AFT_WORKSPACE_CACHE_MATCH", ""), args.lib_only)
        args.log.write_text(json.dumps(expected), encoding="utf-8")
    elif args.phase == "verify":
        expected = json.loads(Path(os.environ["AFT_WORKSPACE_CACHE_EXPECTED"]).read_text(encoding="utf-8"))
        with args.log.open(encoding="utf-8-sig") as log:
            verify(log, expected)
    else:
        with args.log.open(encoding="utf-8-sig") as log:
            stamp(args.target, log)


if __name__ == "__main__":
    main()
