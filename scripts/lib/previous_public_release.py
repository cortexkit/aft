"""Download a previously published AFT installer without GitHub credentials."""

from __future__ import annotations

import argparse
import hashlib
from http.client import HTTPException
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import sys
import time
from typing import Callable, TypeVar
from urllib.error import HTTPError
from urllib.request import Request, urlopen
from zipfile import BadZipFile, ZipFile


API = "https://api.github.com/repos/cortexkit/aft/releases"
TARGETS = ("linux-x64", "darwin-arm64", "windows-x64")
TAG = re.compile(r"v\d+\.\d+\.\d+\Z")
CANDIDATE_TAG = re.compile(r"v\d+\.\d+\.\d+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\Z")
APP_FILES = {"Contents/Info.plist", "Contents/MacOS/ck-aft", "Contents/Resources/CortexKit.icns",
             "Contents/Resources/THIRD-PARTY-NOTICES.md", "Contents/_CodeSignature/CodeResources",
             "Contents/CodeResources"}
T = TypeVar("T")


def previous_release(releases, candidate: str) -> dict:
    eligible = [r for r in releases if not r["draft"] and not r["prerelease"]
                and r["published_at"] and TAG.fullmatch(r["tag_name"]) and r["tag_name"] != candidate]
    if not eligible:
        raise ValueError(f"no public AFT release other than {candidate}")
    # GitHub's list order is based on creation, which can differ from publication.
    return max(eligible, key=lambda release: (release["published_at"], release["id"]))


def fetch(url: str, consume: Callable[..., T]) -> T:
    headers = {"User-Agent": "aft-release-compatibility"}
    # Without a login, all runners behind one address share 60 API calls an hour.
    token = os.environ.get("GITHUB_TOKEN")
    if token and url.startswith(f"{API}?"):
        headers["Authorization"] = f"Bearer {token}"
    delays = (0, 5, 15, 30)
    for delay in delays:
        if delay:
            print(f"Retrying {url} in {delay}s", file=sys.stderr, flush=True)
            time.sleep(delay)
        try:
            with urlopen(Request(url, headers=headers), timeout=30) as reply:
                return consume(reply)
        except HTTPError as error:
            if error.code not in (408, 429, 500, 502, 503, 504) and not (
                    error.code == 403 and error.headers.get("X-RateLimit-Remaining") == "0"):
                raise
            if delay == delays[-1]:
                raise
        except (OSError, HTTPException):
            if delay == delays[-1]:
                raise
    raise AssertionError("the final fetch attempt must succeed or raise")


def list_releases():
    page = 1
    while True:
        rows = fetch(f"{API}?per_page=100&page={page}", json.load)
        if not isinstance(rows, list):
            raise ValueError("GitHub releases response is not a list")
        yield from rows
        if len(rows) < 100:
            return
        page += 1


def extract_program(zip_path: Path, target: str, dest: Path) -> Path:
    name = "ck-aft.exe" if target == "windows-x64" else "ck-aft"
    with ZipFile(zip_path) as archive:
        entries = [entry for entry in archive.infolist() if not entry.is_dir()]
        names = {entry.filename for entry in entries}
        wanted = {name, "aft-mxc-launch.exe"} if target == "windows-x64" else {name}
        if name not in names and target == "darwin-arm64":
            tops = {member.split("/")[0] for member in names}
            if len(tops) == 1:
                app = tops.pop()
                if re.fullmatch(r"[\w .-]+\.app", app):
                    name = f"{app}/Contents/MacOS/ck-aft"
                    wanted = {f"{app}/{member}" for member in APP_FILES}
        if not wanted <= names or len(names) != len(entries):
            raise ValueError(f"{zip_path}: expected {sorted(wanted)}, got {sorted(names)}")
        for member in sorted(wanted):
            entry = archive.getinfo(member)
            if not entry.file_size or stat.S_IFMT(entry.external_attr >> 16) not in (0, stat.S_IFREG):
                raise ValueError(f"{zip_path}: {member} is not a nonempty regular file")
            path = dest.joinpath(*PurePosixPath(member).parts)
            path.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(entry) as src, path.open("xb") as out:
                shutil.copyfileobj(src, out)
            path.chmod(0o755 if member == name else 0o644)
    return dest / name


def verified_archive(archive: Path, checksum: bytes) -> None:
    expected = re.fullmatch(rb"([0-9a-f]{64})  " + re.escape(archive.name.encode("ascii")) + rb"\r?\n", checksum)
    if expected is None:
        raise ValueError(f"{archive}.sha256: expected a checksum for {archive.name}, got {checksum!r}")
    digest = hashlib.sha256()
    with archive.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    if digest.hexdigest().encode("ascii") != expected[1]:
        raise ValueError(f"{archive}: expected SHA-256 {expected[1].decode()}, got {digest.hexdigest()}")


def download(candidate: str, target: str, dest: Path) -> tuple[str, Path]:
    release = previous_release(list_releases(), candidate)
    tag = release["tag_name"]
    archive = dest / f"ck-aft-{target}.zip"
    sidecar = archive.name + ".sha256"
    names = {asset["name"] for asset in release["assets"]}
    if missing := {archive.name, sidecar} - names:
        raise ValueError(f"{tag} is the last public release, but it does not have {sorted(missing)}")
    # Construct public URLs from the repository, tag and asset names; never send a token.
    base = f"https://github.com/cortexkit/aft/releases/download/{tag}"
    checksum = fetch(f"{base}/{sidecar}", lambda reply: reply.read(1024))
    dest.mkdir(parents=True, exist_ok=False)

    def save(reply):
        # A retry starts over instead of appending to a partial download.
        with archive.open("wb") as stream:
            shutil.copyfileobj(reply, stream)

    fetch(f"{base}/{archive.name}", save)
    verified_archive(archive, checksum)
    return tag, extract_program(archive, target, dest)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, help="version under test, including the v prefix")
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("destination", type=Path, help="fresh directory for the verified archive and program")
    args = parser.parse_args()
    if not CANDIDATE_TAG.fullmatch(args.candidate):
        parser.error("--candidate must be vMAJOR.MINOR.PATCH with an optional prerelease suffix")
    try:
        tag, program = download(args.candidate, args.target, args.destination.resolve())
        if output := os.environ.get("GITHUB_OUTPUT"):
            with Path(output).open("a", encoding="utf-8") as stream:
                stream.write(f"program={program}\ntag={tag}\n")
        print(f"Verified public {tag} {args.target}: {program}")
        return 0
    except (OSError, HTTPException, ValueError, KeyError, BadZipFile) as error:
        print(f"previous public release: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
