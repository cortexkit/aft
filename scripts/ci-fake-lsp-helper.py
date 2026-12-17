#!/usr/bin/env python3
"""Ship the test-only fake language server alongside a nextest archive."""

import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys


def stage(destination: Path) -> None:
    build = subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "-p",
            "aft-test-fake-lsp-server",
            "--message-format=json-render-diagnostics",
        ],
        check=True,
        stdout=subprocess.PIPE,
        encoding="utf-8",
    )
    for line in build.stdout.splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "fake-lsp-server"
            and message.get("executable")
        ):
            shutil.copyfile(message["executable"], destination)
            print(f"Staged fake LSP server: {destination}")
            return
    raise SystemExit("Cargo did not report the fake-lsp-server executable")


def prepare(binary: Path) -> None:
    binary = binary.resolve(strict=True)
    # GitHub artifact downloads do not preserve executable permissions.
    if os.name != "nt":
        binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    if sys.platform == "darwin":
        subprocess.run(["codesign", "-f", "-s", "-", str(binary)], check=True)
    subprocess.run([str(binary), "--version"], check=True, timeout=60)
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
        print(f"AFT_TEST_FAKE_LSP_BINARY={binary}", file=env)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=("stage", "prepare"))
    parser.add_argument("archive_directory", type=Path)
    args = parser.parse_args()
    filename = "fake-lsp-server.exe" if os.name == "nt" else "fake-lsp-server"
    binary = args.archive_directory / filename
    (stage if args.phase == "stage" else prepare)(binary)


if __name__ == "__main__":
    main()
