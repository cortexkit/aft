#!/usr/bin/env python3
"""Validate and assemble AFT's installer assets for the GitHub release."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
from zipfile import BadZipFile, ZipFile


BINARIES = ("ck-aft",)
TARGETS = ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "windows-arm64", "windows-x64")
NOTICE = "THIRD-PARTY-NOTICES.md"
# Both macOS ZIPs switch together between app folders and bare programs.
APP_TARGETS = ("darwin-arm64", "darwin-x64")
# Every file of that app, below the app folder. CortexKit's shared step wrote and
# checked their contents on a Mac. The last file is Apple's notarization ticket.
APP_PROGRAM = "Contents/MacOS/ck-aft"
APP_NOTICE = f"Contents/Resources/{NOTICE}"
APP_MEMBERS = (
    "Contents/Info.plist", APP_PROGRAM, "Contents/Resources/CortexKit.icns", APP_NOTICE,
    "Contents/_CodeSignature/CodeResources", "Contents/CodeResources",
)
# The page about AFT on docs.cortexkit.io. The site takes it from the release.
PAGE = Path(__file__).resolve().parents[1] / "docs/module/aft.md"
PAGE_ASSET = "module-aft.md"
CAUSES = PAGE.parents[2] / "causes-aft.json"
PAGE_MARKER = "[//]: # (settings:"
# The oldest CortexKit core whose daemon runs this build as it should.
# Daemons before 0.25.12 refuse the safety marks in AFT's settings declaration
# (issue #2031). Before 0.25.19, a daemon on a new computer doesn't recognise
# AFT as CortexKit's own, so AFT gets none of the vault permissions in its
# manifest: no bots and no saved keys. Before 0.25.37, a daemon installs the
# macOS app but doesn't recognise the program in it as CortexKit's own.
# From 0.25.47 on, an update may change the app folder's name ("Code Tools.app"
# until AFT 0.77.0) and leaves no second folder behind.
# AFT 1.0 has no other way than the service: the approval of a project's
# settings is their only trust, and 0.25.68 is the oldest service that AFT's
# test of it ran against.
REQUIRES_CORE = "0.25.68"
# What `ck upgrade --undo` needs to know about AFT's data. Stores are databases
# that it copies before an upgrade and puts back; the key is the file's path in
# AFT's data folder. Formats are files that it leaves as they are, so it must
# refuse to put back a program that reads only older ones. Retired stores and
# everything AFT rebuilds from nothing are left out: losing them costs no data.
STORES = ("aft.db",)
FORMATS = ("backup_meta", "bash_task")
MAX_FORMAT = 2**31 - 1
# `ck restore` puts a lost computer's backup onto a new one. Nothing of AFT's
# comes back with it: what the backup holds are saved permissions for the old
# computer's folders and records of its commands. A permission must not count
# for a folder that only has the same path, so AFT starts empty and asks again.
# The person's AFT settings come back with the other settings.
RESTORE = {"how": "nothing"}


def find_app(archive: ZipFile) -> str | None:
    """The name of the app folder in a ZIP that holds nothing else, if it is such a ZIP."""
    tops = {name.split("/")[0] for name in archive.namelist()}
    top = tops.pop() if len(tops) == 1 else ""
    return top if top.endswith(".app") and top != ".app" else None


def check_app(path: Path, archive: ZipFile) -> None:
    app = find_app(archive)
    if app is None:
        raise ValueError(f"{path}: expected one app folder and nothing beside it")
    files = {f"{app}/{name}" for name in APP_MEMBERS}
    folders = {f"{parent}/" for name in files for parent in PurePosixPath(name).parents if parent.name}
    entries = [entry for entry in archive.infolist() if entry.filename not in folders]
    if (len(entries) != len(files) or {entry.filename for entry in entries} != files
            or any(not entry.file_size or stat.S_IFMT(entry.external_attr >> 16) not in (0, stat.S_IFREG) for entry in entries)):
        raise ValueError(f"{path}: expected only these nonempty files in {app}: {', '.join(sorted(APP_MEMBERS))}")
    if not archive.getinfo(f"{app}/{APP_PROGRAM}").external_attr >> 16 & stat.S_IXUSR:
        raise ValueError(f"{path}: {APP_PROGRAM} must be executable")


def check_archives(directory: Path, macos_app: bool) -> list[Path]:
    archives = {
        directory / f"{binary}-{target}.zip": (target, binary)
        for target in TARGETS
        for binary in BINARIES
    }
    sidecars = {path: path.with_suffix(".zip.sha256") for path in archives}
    expected = {path.name for path in (*archives, *sidecars.values())}
    actual = {path.name for path in directory.iterdir()}
    if expected != actual:
        raise ValueError(f"wrong asset inventory: missing {sorted(expected - actual)}; unexpected {sorted(actual - expected)}")

    for path, (target, binary) in archives.items():
        digest = hashlib.sha256()
        with path.open("rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
        sidecar = sidecars[path]
        if sidecar.read_bytes() != f"{digest.hexdigest()}  {path.name}\n".encode("ascii"):
            raise ValueError(f"{sidecar}: checksum does not match the ZIP")
        windows = target.startswith("windows-")
        members = {f"{binary}.exe", "aft-mxc-launch.exe"} if windows else {binary}
        members.add(NOTICE)
        with ZipFile(path) as archive:
            if macos_app and target in APP_TARGETS:
                check_app(path, archive)
                if archive.testzip() is not None:
                    raise ValueError(f"{path}: ZIP integrity check failed")
                continue
            entries = archive.infolist()
            if (len(entries) != len(members) or {entry.filename for entry in entries} != members
                    or any(not entry.file_size or stat.S_ISLNK(entry.external_attr >> 16) for entry in entries)):
                names = " and ".join(sorted(members))
                raise ValueError(f"{path}: expected only nonempty files at the ZIP root: {names}")
            if not windows:
                mode = archive.getinfo(binary).external_attr >> 16
                if not stat.S_ISREG(mode) or not mode & stat.S_IXUSR:
                    raise ValueError(f"{path}: {binary} must be a regular executable")
            if archive.testzip() is not None:
                raise ValueError(f"{path}: ZIP integrity check failed")
    return [*archives, *sidecars.values()]


def unique_keys(pairs: list[tuple[str, object]]) -> dict:
    """Keep json.loads from silently using the last of several equal keys."""
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError(f"duplicate JSON keys among: {', '.join(sorted(key for key, _ in pairs))}")
    return result


def check_versions(manifest: dict, field: str) -> dict:
    versions = manifest.get(field, {})
    if not isinstance(versions, dict):
        raise ValueError(f"{field} must be a JSON object")
    for name, version in versions.items():
        # bool is a subclass of int, so compare the exact type.
        if type(version) is not int or not 1 <= version <= MAX_FORMAT:
            raise ValueError(f"{field}.{name} must be an integer from 1 to {MAX_FORMAT}")
    return versions


def check_manifest(path: Path) -> None:
    manifest = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_keys)
    if not isinstance(manifest, dict):
        raise ValueError("manifest must be a JSON object")
    unknown = manifest.keys() - {"requires_core", "binaries", "stores", "formats", "restore"}
    if unknown:
        raise ValueError(f"unknown manifest keys: {', '.join(sorted(unknown))}")
    floor = manifest.get("requires_core")
    if not isinstance(floor, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", floor):
        raise ValueError("requires_core must be a MAJOR.MINOR.PATCH string")

    binaries = manifest.get("binaries", {})
    if not isinstance(binaries, dict):
        raise ValueError("binaries must be a JSON object")
    for name, entry in binaries.items():
        if not isinstance(entry, dict) or entry.keys() != {"reports"}:
            raise ValueError(f"binaries.{name} must contain only a reports key")
        if not isinstance(entry["reports"], str) or not entry["reports"].strip():
            raise ValueError(f"binaries.{name}.reports must be a non-empty string")

    stores = check_versions(manifest, "stores")
    for name in stores:
        if re.search(r"[\\:]", name) or any(part in ("", ".", "..") for part in name.split("/")):
            raise ValueError(f"stores key {name!r} must be a relative path with / separators")
    formats = check_versions(manifest, "formats")
    for name in formats:
        if not re.fullmatch(r"[a-z0-9][a-z0-9._-]{0,63}", name):
            raise ValueError(f"formats name {name!r} must be 1 to 64 of a-z, 0-9, '.', '_' and '-', starting with a letter or digit")
    both = stores.keys() & formats.keys()
    if both:
        raise ValueError(f"names in both stores and formats: {', '.join(sorted(both))}")
    if manifest.get("restore", RESTORE) != RESTORE:
        raise ValueError(f"restore must be {json.dumps(RESTORE)}")


def read_formats(binary: Path) -> dict:
    """The number the shipped program itself reports for each declared store and format."""
    report = json.loads(
        subprocess.check_output([binary, "--formats"], text=True, timeout=15), object_pairs_hook=unique_keys,
    )
    reported = report.get("stores") if isinstance(report, dict) else None
    if not isinstance(reported, dict):
        raise ValueError(f"{binary} --formats reports no stores object")
    missing = [name for name in (*STORES, *FORMATS) if name not in reported]
    if missing:
        raise ValueError(f"{binary} --formats does not report: {', '.join(missing)}")
    return {
        "stores": {name: reported[name] for name in STORES},
        "formats": {name: reported[name] for name in FORMATS},
    }


def read_page(path: Path) -> bytes:
    """The page without the marker lines that only its generator needs."""
    lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
    page = "".join(line for line in lines if not line.startswith(PAGE_MARKER))
    if not page.startswith("# ") or page.count("\n## Settings\n") != 1:
        raise ValueError(f"{path}: expected a title on the first line and one '## Settings' part")
    return page.encode("utf-8")


def write_notices(directory: Path, output: Path) -> None:
    """Put each ZIP's notices beside the bare aft-<platform> binary, which can't contain them."""
    for target in TARGETS:
        # The bare binaries and npm packages say win32 where the ZIPs say windows.
        platform = target.replace("windows-", "win32-")
        with ZipFile(directory / f"{BINARIES[0]}-{target}.zip") as archive:
            (output / f"THIRD-PARTY-NOTICES-{platform}.md").write_bytes(
                archive.read(f"{app}/{APP_NOTICE}" if (app := find_app(archive)) else NOTICE)
            )


def check_reported_version(reports: str, tag: str) -> None:
    if reports != (expected := f"aft {tag.removeprefix('v')}"):
        raise ValueError(f"release binary reports {reports!r}, expected {expected!r}")


def read_version(binary: Path) -> str:
    return subprocess.check_output([binary, "--version"], text=True, timeout=15).rstrip("\n")


def check_version(path: Path, tag: str, program: Path | None) -> None:
    """Check that already assembled assets, and the program beside them, are the tag's version."""
    check_manifest(path)
    entry = json.loads(path.read_text(encoding="utf-8")).get("binaries", {}).get(BINARIES[0])
    if entry is None:
        raise ValueError(f"{path} names no version of {BINARIES[0]}")
    check_reported_version(entry["reports"], tag)
    if program is not None:
        check_reported_version(read_version(program), tag)


def assemble(directory: Path, output: Path, tag: str | None, macos_app: bool = False) -> None:
    assets = check_archives(directory, macos_app)
    page = read_page(PAGE)
    # Renaming the packaged executable to ck-aft does not change its version output.
    reports = read_version(output / "aft-linux-x64")
    if tag is None:
        # A rehearsal has no tag, so the program itself names the version.
        if not re.fullmatch(r"aft [0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?", reports):
            raise ValueError(f"release binary reports {reports!r}, expected 'aft' and a version")
    else:
        check_reported_version(reports, tag)

    versions = read_formats(output / "aft-linux-x64")
    causes = CAUSES.read_bytes()
    if subprocess.check_output([output / "aft-linux-x64", "--causes"], timeout=15) != causes:
        raise ValueError(f"{CAUSES.name} differs from the tested program's --causes output")

    path = output / "release-manifest.json"
    manifest = {"requires_core": REQUIRES_CORE, "binaries": {"ck-aft": {"reports": reports}}, **versions, "restore": RESTORE}
    path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    check_manifest(path)
    for asset in assets:
        shutil.copyfile(asset, output / asset.name)
    write_notices(directory, output)
    for name, contents in ((PAGE_ASSET, page), (CAUSES.name, causes)):
        (output / name).write_bytes(contents)
        (output / f"{name}.sha256").write_bytes(
            f"{hashlib.sha256(contents).hexdigest()}  {name}\n".encode("ascii")
        )
    print(f"Verified {len(assets) // 2} installer ZIPs and their sidecars; wrote {path}, {PAGE_ASSET}, and {CAUSES.name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    assembly = commands.add_parser("assemble")
    assembly.add_argument("directory", type=Path)
    assembly.add_argument("output", type=Path)
    # Required choice: a release that lost its tag must not pass as a rehearsal.
    version = assembly.add_mutually_exclusive_group(required=True)
    version.add_argument("--tag", help="the release tag the program's version must match")
    version.add_argument("--rehearsal", action="store_true", help="take the version from the program")
    # The release workflow passes its switch, so a ZIP of the other form is refused.
    assembly.add_argument("--macos-app", choices=("true", "false"), default="false",
                          help="whether both macOS ZIPs hold apps instead of bare programs")
    check = commands.add_parser("check-manifest")
    check.add_argument("manifest", type=Path)
    tagged = commands.add_parser("check-version")
    tagged.add_argument("manifest", type=Path)
    tagged.add_argument("--tag", required=True, help="the release tag the version must match")
    tagged.add_argument("--program", type=Path, help="also ask this program for its version")
    args = parser.parse_args()
    try:
        if args.command == "assemble":
            assemble(args.directory, args.output, args.tag, args.macos_app == "true")
        elif args.command == "check-version":
            check_version(args.manifest, args.tag, args.program)
            print(f"{args.manifest} is version {args.tag}")
        else:
            check_manifest(args.manifest)
            print(f"Validated {args.manifest}")
    except (BadZipFile, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"release assets: {error}\n")


if __name__ == "__main__":
    main()
