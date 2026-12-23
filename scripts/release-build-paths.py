#!/usr/bin/env python3
"""Keep the build machine's folder names out of the shipped programs.

Rust puts the source path of every possible panic into the program, and with it
the build machine's user name and folder layout. `configure` makes a release
build use neutral names instead; `check` refuses a program that still names a
folder of the machine it runs on, so run it in the job that built the program.

Only release jobs call this. The flags change every compiler-cache key, so test
and pull request builds must stay without them.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
# Rust's own prebuilt libraries and the cross build containers already use
# these two names, so every platform's panics and symbols look the same.
CARGO, RUST = "/cargo", "/rust"
# C sources also embed their path, which rustc's flag doesn't reach. Microsoft's
# compiler has only an undocumented option for it (-d1trimfile), and it would
# need every spelling: aws-lc-sys compiles through Windows' short path names.
# So on Windows the Cargo home itself gets a neutral name.
WINDOWS_CARGO_HOME = "C:\\cargo"


def machine_folders(cargo_home: Path) -> list[tuple[Path, str]]:
    """Folders of this machine and their neutral names; rustc prefers later entries."""
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    folders = [(Path.home(), "/build")]
    for name, neutral in (("RUNNER_TEMP", "/build"), ("AFT_CI_TARGET_DIR", "/aft/target")):
        if os.environ.get(name):
            folders.append((Path(os.environ[name]), neutral))
    return [*folders, (ROOT, "/aft"), (cargo_home, CARGO), (sysroot, RUST)]


def current_cargo_home() -> Path:
    return Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")


def configure(target: str) -> None:
    lines = []
    cargo_home = current_cargo_home()
    if os.name == "nt":
        cargo_home = Path(WINDOWS_CARGO_HOME)
        # The cache action expects this folder to exist.
        (cargo_home / "bin").mkdir(parents=True, exist_ok=True)
        lines.append(f"CARGO_HOME={cargo_home}")
    flags = [f"--remap-path-prefix={folder}={neutral}" for folder, neutral in machine_folders(cargo_home)]
    if any(character.isspace() for flag in flags for character in flag):
        raise ValueError(f"Cargo splits these flags at spaces, so no folder may contain one: {flags}")
    # Cargo adds this variable to the target's flags in .cargo/config.toml. The
    # general flags variable would replace those, and with them the static C
    # runtime of the Windows programs.
    lines.append(f"CARGO_TARGET_{target.upper().replace('-', '_')}_RUSTFLAGS={' '.join(flags)}")
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
        env.writelines(line + "\n" for line in lines)
    print("\n".join(lines))


def windows_short_path(path: Path) -> str:
    """The Windows short-path form, such as C:\\Users\\RUNNER~1, which some build scripts use."""
    import ctypes

    buffer = ctypes.create_unicode_buffer(32768)
    length = ctypes.windll.kernel32.GetShortPathNameW(str(path), buffer, len(buffer))
    return buffer.value if length else str(path)


def comparable(data: bytes) -> bytes:
    # Windows paths mix both separators and ignore case.
    return data.replace(b"/", b"\\").lower() if os.name == "nt" else data


def check(binaries: list[Path], extra: list[str]) -> bool:
    forbidden = set(extra)
    for folder, _ in machine_folders(current_cargo_home()):
        if str(folder) not in (CARGO, RUST, WINDOWS_CARGO_HOME):
            forbidden.update({str(folder), str(folder.resolve())})
            if os.name == "nt":
                forbidden.add(windows_short_path(folder))
    named = 0
    for binary in binaries:
        named_before = named
        original = binary.read_bytes()
        data = comparable(original)
        for name in sorted(forbidden):
            needle = comparable(name.encode())
            count = data.count(needle)
            if count:
                named += 1
                start = data.index(needle)
                example = original[start:start + 200].split(b"\0")[0].decode("utf-8", "replace")
                print(f"::error::{binary} names the build machine's folder {name} {count} times, "
                      f"for example {example!r}", file=sys.stderr)
        if named == named_before:
            print(f"{binary}: no trace of {len(forbidden)} build machine folders")
    return named == 0


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    configuring = commands.add_parser("configure", help="set the flags for the job's later steps")
    configuring.add_argument("--target", required=True)
    checking = commands.add_parser("check", help="refuse programs that name a folder of this machine")
    checking.add_argument("binaries", nargs="+", type=Path)
    checking.add_argument("--also", action="append", default=[], help="a further folder, such as one of a build container")
    args = parser.parse_args()
    if args.command == "configure":
        configure(args.target)
    elif not check(args.binaries, args.also):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
