#!/usr/bin/env python3
"""Stored folders of compiled third-party crates for the GitHub test runs.

`key` and `restored` run in every job that reads a folder, `prune` and
`replace` in the main-only job that writes one, and `health` once a day.
Nothing compiled from this repository's own crates is ever kept: `prune`
removes it before a folder is saved, and `restored` removes it again after a
folder is unpacked, so tests always run code compiled in their own job.

A "unit" below is Cargo's: one compiled result of a package (library, build
script or that script's output) for one set of features and flags, identified
by a 16-digit hash in its folder and file names.
"""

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
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, Request, build_opener


MAIN = "refs/heads/main"
FAMILY = "aft-deps-v1"
UNIT_HASH = r"[0-9a-f]{16}"
LEGACY_UNIT = re.compile(rf"(.+)-({UNIT_HASH})")
ANSI = re.compile(r"\x1b\[[0-9;]*m")
# `health` finds this step in the job list and this marker in the job log.
RESTORE_STEP = "Restore stored dependencies"
MARKER = "Stored dependencies: "
HEALTH_RUNS = 3


def command(*args: str) -> str:
    return subprocess.check_output(args, encoding="utf-8")


def workspace_packages() -> list[dict]:
    return json.loads(command("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))["packages"]


def third_party_packages(lockfile: str) -> dict[str, set[str]]:
    """Name to versions of every locked package that has a registry or Git source."""
    packages: dict[str, set[str]] = {}
    for block in lockfile.split("[[package]]")[1:]:
        fields = dict(re.findall(r'^(name|version|source) = "([^"]+)"$', block, re.M))
        if "source" in fields:
            packages.setdefault(fields["name"], set()).add(fields["version"])
    return packages


# --- key ---------------------------------------------------------------------

def dependency_digest(lockfile: str, packages: list[dict]) -> str:
    """Digest the inputs that select third-party units; our own version numbers don't."""
    locked = [block for block in lockfile.split("[[package]]")[1:] if "\nsource = " in block]
    requested = sorted(
        [package["name"], package["features"], sorted(
            [dep["name"], dep["kind"] or "", dep["target"] or "", dep["features"], dep["optional"],
             dep["uses_default_features"], "" if dep.get("path") else dep["req"]]
            for dep in package["dependencies"]
        )]
        for package in packages
    )
    return hashlib.sha256(json.dumps([locked, requested], sort_keys=True).encode()).hexdigest()[:16]


def compiler_digest() -> str:
    # The root manifest holds the build profiles; .cargo/config.toml holds the
    # flags. LIBSQLITE3_FLAGS changes the SQLite that is compiled. Version lines
    # are left out: they change with every release, but not how crates compile.
    profiles = re.sub(r"^version = .*\n", "", Path("Cargo.toml").read_text(encoding="utf-8"), flags=re.M)
    settings = [command("rustc", "-vV"), command("cargo", "-V"), profiles,
                Path(".cargo/config.toml").read_text(encoding="utf-8")]
    settings += [os.environ.get(name, "") for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "LIBSQLITE3_FLAGS")]
    if os.environ["RUNNER_OS"] != "Linux":
        # C code compiled against another SDK may not link. On Linux one folder
        # serves two images on purpose: it is written on the older one, whose C
        # library symbols the newer one also has.
        settings.append(os.environ.get("ImageOS", ""))
    return hashlib.sha256(json.dumps(settings).encode()).hexdigest()[:16]


def cache_key(folder: str) -> tuple[str, str]:
    prefix = f"{FAMILY}-{folder}-{compiler_digest()}-"
    lockfile = Path("Cargo.lock").read_text(encoding="utf-8")
    return prefix + dependency_digest(lockfile, workspace_packages()), prefix


# --- folder contents ---------------------------------------------------------

def remove(path: Path) -> None:
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    else:
        path.unlink()


def prune(target: Path, keep: set[str]) -> tuple[int, int, int]:
    """Leave only units of the packages in `keep`; return units, packages, bytes."""
    units = 0
    kept: set[str] = set()
    profiles = [directory for directory in (*target.glob("*"), *target.glob("*/*"))
                if (directory / "build").is_dir() or (directory / ".fingerprint").is_dir()]
    for entry in list(target.iterdir()) if target.is_dir() else []:
        if not any(entry == profile or entry in profile.parents for profile in profiles):
            remove(entry)
    for profile in profiles:
        if profile.parent != target:
            for entry in list(profile.parent.iterdir()):
                if entry not in profiles:
                    remove(entry)
        hashes = set()
        for entry in list(profile.iterdir()):
            if entry.name not in ("build", ".fingerprint", "deps"):
                remove(entry)
        for bucket in (profile / ".fingerprint", profile / "build"):
            for entry in list(bucket.iterdir()) if bucket.is_dir() else []:
                # Cargo 1.100 stores build/<package>/<hash>/; older versions store
                # .fingerprint/<package>-<hash>/ and build/<package>-<hash>/.
                legacy = LEGACY_UNIT.fullmatch(entry.name)
                name = legacy[1] if legacy else entry.name
                if name not in keep or not entry.is_dir():
                    remove(entry)
                    continue
                kept.add(name)
                if legacy and bucket.name == ".fingerprint":
                    hashes.add(legacy[2])
                elif not legacy:
                    units += sum(1 for unit in entry.iterdir() if unit.is_dir())
        units += len(hashes)
        deps = profile / "deps"
        for entry in list(deps.iterdir()) if deps.is_dir() else []:
            # Older versions put every unit's output here, its hash in the file name.
            found = re.search(rf"-({UNIT_HASH})(?:\.|$)", entry.name)
            if found is None or found[1] not in hashes:
                remove(entry)
    size = sum(path.stat().st_size for path in target.rglob("*") if path.is_file() and not path.is_symlink())
    return units, len(kept), size


def prune_workspace(target: Path) -> tuple[int, int, int]:
    own = {package["name"] for package in workspace_packages()}
    return prune(target, set(third_party_packages(Path("Cargo.lock").read_text(encoding="utf-8"))) - own)


def restored(target: Path, folder: str, key: str, matched: str) -> str:
    """Report a restore in one line, which `health` reads back from the log."""
    match = "none" if not matched else "exact" if matched == key else "older"
    units, packages, size = prune_workspace(target) if matched else (0, 0, 0)
    return f"{MARKER}{folder} match={match} packages={packages} units={units} size={size // 1_000_000}MB"


# --- GitHub ------------------------------------------------------------------

class DropAuthorization(HTTPRedirectHandler):
    """Job logs redirect to signed storage URLs, which refuse a second credential."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is not None:
            redirected.remove_header("Authorization")
        return redirected


def github(method: str, endpoint: str, **params) -> bytes:
    query = "?" + urlencode(params) if params else ""
    req = Request(
        f"{os.environ['GITHUB_API_URL']}/repos/{os.environ['GITHUB_REPOSITORY']}{endpoint}{query}",
        method=method,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    tries = 3 if method == "GET" else 1
    for left in reversed(range(tries)):
        try:
            with build_opener(DropAuthorization).open(req, timeout=60) as response:
                return response.read()
        except (HTTPError, URLError, TimeoutError) as error:
            # GitHub now and then answers a read with 502. That says nothing
            # about the stored folders, so it must not turn the check red.
            if left == 0 or (isinstance(error, HTTPError) and error.code < 500):
                raise
            time.sleep(10)
    raise AssertionError("unreachable")


def replace(folder: str, key: str, api=github) -> None:
    """Delete main's older copies of a folder just before its successor is saved.

    Old and new copies of all folders together would exceed the repository's
    10 GB, and GitHub would then evict whichever folder was read least recently.
    """
    listed = json.loads(api("GET", "/actions/caches", key=f"{FAMILY}-{folder}-", ref=MAIN, per_page=100))
    for entry in listed["actions_caches"]:
        if entry["ref"] == MAIN and entry["key"] != key:
            api("DELETE", f"/actions/caches/{entry['id']}")
            print(f"Deleted {entry['key']} ({entry['size_in_bytes']} bytes)")


# --- health ------------------------------------------------------------------

def job_result(log: str) -> dict | None:
    """What one job restored, and how many third-party crates it still compiled."""
    log = ANSI.sub("", log)
    marker = re.search(re.escape(MARKER) + r"(\S+) match=(\w+) packages=(\d+) units=\d+ size=(\d+)MB", log)
    if marker is None:
        return None
    # Cargo prints a local path after the version of this repository's crates.
    compiled = set(re.findall(r"Compiling (\S+ v\S+)(?! \((?:/|[A-Za-z]:))(?=\s|$)", log))
    packages = int(marker[3])
    return {"folder": marker[1], "match": marker[2], "packages": packages, "mb": int(marker[4]),
            "compiled": len(compiled), "served": marker[2] != "none" and len(compiled) * 2 <= packages}


def run_results(run_id: int, api=github) -> list[dict]:
    results = []
    page = 1
    while True:
        jobs = json.loads(api("GET", f"/actions/runs/{run_id}/jobs", per_page=100, page=page))["jobs"]
        for job in jobs:
            if any(step["name"] == RESTORE_STEP and step["conclusion"] == "success" for step in job["steps"]):
                log = api("GET", f"/actions/jobs/{job['id']}/logs").decode("utf-8", "replace")
                result = job_result(log)
                if result is not None:
                    results.append({"job": job["name"], **result})
        if len(jobs) < 100:
            return results
        page += 1


def health(api=github) -> int:
    """Fail when the last main and train runs all got nothing out of the stored folders."""
    runs = json.loads(api("GET", "/actions/workflows/tests.yml/runs", event="push",
                          status="completed", per_page=50))["workflow_runs"]
    useful = []
    for run in runs:
        if run["conclusion"] not in ("success", "failure"):
            continue
        # Main builds nothing when a train run already tested its files.
        if run["head_branch"] != "main" and not run["head_branch"].startswith("train/"):
            continue
        results = run_results(run["id"], api)
        if not results:
            continue  # This run predates the stored folders or never reached a build.
        served = sum(result["served"] for result in results)
        print(f"Run {run['id']} ({run['head_sha'][:9]}): {served} of {len(results)} builds used a stored folder")
        for result in results:
            print("  {job}: {folder} {match}, {mb} MB, {compiled} third-party crates compiled "
                  "against {packages} stored".format(**result))
        useful.append(served * 2 >= len(results))
        if len(useful) == HEALTH_RUNS:
            break
    if len(useful) == HEALTH_RUNS and not any(useful):
        print(f"::error title=Stored dependencies save nothing::In each of the last {HEALTH_RUNS} full runs, "
              "fewer than half of the builds got their third-party crates from a stored folder. "
              "The lines above show each build; .github/workflows/dependency-cache.yml writes the folders.")
        return 1
    print(f"Stored dependencies are useful in {sum(useful)} of {len(useful)} checked runs")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=("key", "restored", "prune", "replace", "health"))
    parser.add_argument("--folder")
    parser.add_argument("--key", default="")
    parser.add_argument("--matched", default="")
    parser.add_argument("--target", type=Path, default=Path("target"))
    args = parser.parse_args()
    if args.phase == "key":
        key, prefix = cache_key(args.folder)
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print(f"key={key}\nprefix={prefix}", file=output)
        print(key)
    elif args.phase == "restored":
        line = restored(args.target, args.folder, args.key, args.matched)
        print(line)
        print(f"::notice title=Stored dependencies::{line.removeprefix(MARKER)}")
    elif args.phase == "prune":
        units, packages, size = prune_workspace(args.target)
        print(f"Kept {units} units of {packages} third-party packages, {size // 1_000_000} MB before compression")
    elif args.phase == "replace":
        replace(args.folder, args.key)
    else:
        return health()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
