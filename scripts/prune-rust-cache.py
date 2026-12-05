#!/usr/bin/env python3
"""Keep current main caches for dependency and workspace build lanes."""

from __future__ import annotations

from collections import defaultdict
from datetime import datetime, timedelta, timezone
import json
import os
import re
from urllib.parse import urlencode
from urllib.request import Request, urlopen


MAIN = "refs/heads/main"
SWATINEM_FAMILIES = (
    "aft-rust-v",
    "v0-rust-unit-",
    "v0-rust-e2e-",
    "v0-rust-release-",
    "aft-aarch64-pc-windows-msvc-",
)
# Protect keys an overlapping workflow run may still be using.
RECENT_ACCESS_WINDOW = timedelta(hours=6)
WORKSPACE_FAMILY = "aft-workspace-v"
WORKSPACE_LANES = ("linux-archive", "macos-libtest", "windows-x64-archive", "windows-arm64-archive")
PAGE_SIZE = 100
API_ERRORS = (OSError, AttributeError, KeyError, TypeError, ValueError)


def request(method: str, endpoint: str, **params):
    base = os.environ["GITHUB_API_URL"]
    repo = os.environ["GITHUB_REPOSITORY"]
    query = "?" + urlencode(params) if params else ""
    req = Request(
        f"{base}/repos/{repo}{endpoint}{query}",
        method=method,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    with urlopen(req, timeout=10) as response:
        body = response.read()
        return json.loads(body) if body else None


def list_main_caches(api, family: str) -> list[dict]:
    by_id = {}
    page = 1
    while True:
        entries = api("GET", "/actions/caches", key=family,
                      ref=MAIN, per_page=PAGE_SIZE, page=page)["actions_caches"]
        for entry in entries:
            if entry["ref"] == MAIN and type(entry["id"]) is int:
                by_id[entry["id"]] = entry
        if len(entries) < PAGE_SIZE:
            return list(by_id.values())
        page += 1


def cache_time(value: str) -> datetime:
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def prune_dependency_family(api, family: str, listed: list[dict], recent_since: datetime) -> None:
    prefix = re.escape(family)
    if family == "aft-rust-v":
        prefix += r"[0-9]+-"
    # Strip only the manifest/lockfile digest; keep all compatibility fields.
    key_pattern = re.compile(
        rf"(?P<lane>{prefix}[A-Za-z0-9_-]+-[A-Za-z_]+-[A-Za-z0-9_]+-[0-9a-f]{{8}})-[0-9a-f]{{8}}"
    )
    lanes = defaultdict(list)
    for entry in listed:
        key = key_pattern.fullmatch(entry["key"])
        if key:
            lanes[key["lane"]].append(entry)
    for entries in lanes.values():
        newest = max(entries, key=lambda entry: (cache_time(entry["created_at"]), entry["id"]))
        for entry in entries:
            if entry is newest or cache_time(entry["last_accessed_at"]) >= recent_since:
                print(f"Kept {entry['key']} ({entry['size_in_bytes']} bytes)")
            else:
                delete(api, entry["id"], entry["key"], entry["size_in_bytes"])


def delete(api, cache_id, key, size):
    try:
        api("DELETE", f"/actions/caches/{cache_id}")
    except API_ERRORS as exc:
        print(f"Cache prune warning: could not delete {key}: {exc}")
    else:
        print(f"Deleted {key} ({size} bytes)")


def prune_workspace_lanes(api, listed, started):
    for lane in WORKSPACE_LANES:
        pattern = re.compile(rf"{WORKSPACE_FAMILY}1-{lane}-[0-9a-f]{{64}}-[0-9a-f]{{40}}")
        entries = [entry for entry in listed if pattern.fullmatch(entry["key"])]
        entries.sort(key=lambda entry: (entry["created_at"], entry["id"]), reverse=True)
        if not entries:
            continue
        current = entries[0]
        print(f"Workspace cache {current['key']}: {current['size_in_bytes']} compressed bytes "
              f"(created {current['created_at']})")
        if cache_time(current["created_at"]) < started:
            continue  # Do not delete the previous baseline when a replacement save failed.
        for entry in entries[1:]:
            delete(api, entry["id"], entry["key"], entry["size_in_bytes"])


def main(api=request, *, now: datetime | None = None) -> None:
    if os.environ.get("GITHUB_REF") != MAIN:
        print("Cache prune skipped: not on main")
        return

    recent_since = (now or datetime.now(timezone.utc)) - RECENT_ACCESS_WINDOW
    for family in SWATINEM_FAMILIES:
        try:
            prune_dependency_family(api, family, list_main_caches(api, family), recent_since)
        except API_ERRORS as exc:
            print(f"Cache prune warning: could not prune {family}: {exc}")

    try:
        run_id = int(os.environ["GITHUB_RUN_ID"])
        attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
        run = api("GET", f"/actions/runs/{run_id}/attempts/{attempt}")
        started = cache_time(run["run_started_at"])
    except API_ERRORS as exc:
        print(f"Cache prune warning: could not establish run start time: {exc}")
    else:
        try:
            prune_workspace_lanes(api, list_main_caches(api, WORKSPACE_FAMILY), started)
        except API_ERRORS as exc:
            print(f"Cache prune warning: could not prune workspace targets: {exc}")
    try:
        usage = api("GET", "/actions/cache/usage")
        print(f"Repository cache total: {usage['active_caches_count']} entries, "
              f"{usage['active_caches_size_in_bytes']} bytes")
    except API_ERRORS as exc:
        print(f"Cache prune warning: could not read repository total: {exc}")


if __name__ == "__main__":
    main()
