#!/usr/bin/env python3
"""Download a single Actions artifact from the current run."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from time import monotonic, sleep
from urllib.parse import urlencode


# The 2.9 GB Linux nextest archive has taken up to 485 s on a healthy runner,
# plus 12 s to verify. The smaller macOS and Windows archives transfer faster.
LINUX_ARCHIVE_SECONDS = 540
OTHER_ARCHIVE_SECONDS = 240
SMALL_ARTIFACT_SECONDS = 60
RETRY_PAUSES = (60, 120)


class DownloadError(Exception):
    pass


def run_phase(deadline, label, command, **kwargs):
    remaining = deadline - monotonic()
    try:
        if remaining <= 0:
            raise subprocess.TimeoutExpired(command, remaining)
        result = subprocess.run(command, timeout=remaining, **kwargs)
    except subprocess.TimeoutExpired:
        raise DownloadError(f"{label}: attempt deadline exceeded") from None
    if result.returncode:
        # Don't print command arguments: the blob URL is a signed credential.
        raise DownloadError(f"{label} failed (exit {result.returncode})")
    return result.stdout


def curl(deadline, label, url, *args, token=None):
    command = ["curl", "--disable", "--fail", "--silent", "--show-error", *args]
    auth = {}
    if token:
        # Keep the token out of the command line and pass it only to the API.
        command.extend(("--header", "@-"))
        auth["input"] = f"Authorization: Bearer {token}\n"
    return run_phase(deadline, label, [*command, "--url", url],
                     stdout=subprocess.PIPE, text=True, **auth)


def verify_zstd(deadline, archive):
    size_file = archive.with_name(archive.name + ".size")
    if not archive.is_file() or not size_file.is_file():
        raise DownloadError(f"Missing archive or producer size record: {archive.name}")
    expected = size_file.read_text(encoding="ascii").rstrip("\n")
    if not expected.isdecimal() or expected.startswith("0"):
        raise DownloadError(f"Invalid producer size record: {size_file.name}")
    actual = archive.stat().st_size
    if str(actual) != expected:
        raise DownloadError(f"Archive size mismatch: {archive.name} (expected {expected} bytes, got {actual})")
    run_phase(deadline, "zstd verification", ["zstd", "--test", "--", str(archive)])


def download_attempt(repo_api, run_id, token, name, dest, zstd_name, seconds):
    deadline = monotonic() + seconds
    query = urlencode({"name": name})
    listing = curl(deadline, "Artifact lookup", f"{repo_api}/actions/runs/{run_id}/artifacts?{query}", token=token)
    found = [artifact for artifact in json.loads(listing)["artifacts"]
             if artifact["name"] == name and not artifact["expired"]]
    if not found:
        raise DownloadError(f"No unexpired artifact named {name!r} in run {run_id}")
    # A repeated job uploads its files again, and GitHub keeps the earlier ones in
    # the same run. The ids aren't in order of time.
    artifact_id = max(found, key=lambda artifact: (artifact["created_at"], artifact["id"]))["id"]

    # Keep incomplete ZIPs and unverified files off the shared destination.
    # Staging on the same volume lets us publish by rename, not a second copy.
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".artifact-", dir=dest) as temporary:
        staging = Path(temporary)
        archive = staging / "artifact.zip"
        extracted = staging / "files"
        blob = curl(deadline, "Artifact ZIP redirect", f"{repo_api}/actions/artifacts/{artifact_id}/zip",
                    "--output", os.devnull, "--write-out", "%{redirect_url}", token=token)
        if not blob:
            raise DownloadError("Artifact ZIP endpoint did not return a download URL")
        curl(deadline, "Artifact ZIP download", blob, "--location", "--speed-limit", "65536",
             "--speed-time", "45", "--output", str(archive))
        run_phase(deadline, "Artifact ZIP extraction", [sys.executable, "-m", "zipfile", "-e", str(archive), str(extracted)])
        if zstd_name:
            verify_zstd(deadline, extracted / zstd_name)

        for path in extracted.rglob("*"):
            target = dest / path.relative_to(extracted)
            if path.is_dir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                path.replace(target)


def retry_download(repo_api, run_id, token, name, dest, zstd_name, seconds):
    for attempt, pause in enumerate((0, *RETRY_PAUSES), 1):
        if pause:
            print(f"Waiting {pause} s before the next artifact attempt", flush=True)
            sleep(pause)
        print(f"Downloading {name!r} (attempt {attempt} of 3, deadline {seconds} s)", flush=True)
        try:
            download_attempt(repo_api, run_id, token, name, dest, zstd_name, seconds)
        except (DownloadError, OSError, ValueError, KeyError) as error:
            print(f"Artifact attempt {attempt} failed: {error}", file=sys.stderr, flush=True)
        else:
            return 0
    return 1


def main():
    repo_api = f"{os.environ['GITHUB_API_URL']}/repos/{os.environ['GITHUB_REPOSITORY']}"
    zstd_name = os.environ.get("ARTIFACT_ZSTD", "")
    seconds = SMALL_ARTIFACT_SECONDS
    if zstd_name:
        seconds = LINUX_ARCHIVE_SECONDS if os.environ["RUNNER_OS"] == "Linux" else OTHER_ARCHIVE_SECONDS
    return retry_download(repo_api, os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_TOKEN"],
                          os.environ["ARTIFACT_NAME"], Path(os.environ["ARTIFACT_DEST"]), zstd_name, seconds)


if __name__ == "__main__":
    sys.exit(main())
