#!/usr/bin/env python3
"""Give the npm packages that hold the aft binary its notices and AFT's license.

The release generates THIRD-PARTY-NOTICES.md for each target and checks it inside
the installer ZIPs. The npm packages ship the same binaries, so they get the same
files from there instead of generating them again. Where a ZIP holds a macOS app,
the notices lie inside the app.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import shutil
from zipfile import BadZipFile, ZipFile


NOTICE = "THIRD-PARTY-NOTICES.md"
NOTICE_IN_ZIP = re.compile(rf"(?:[^/]+\.app/Contents/Resources/)?{re.escape(NOTICE)}")
# npm calls Windows win32; the installer ZIPs call it windows.
PLATFORMS = {
    "darwin-arm64": "darwin-arm64",
    "darwin-x64": "darwin-x64",
    "linux-arm64": "linux-arm64",
    "linux-x64": "linux-x64",
    "win32-arm64": "windows-arm64",
    "win32-x64": "windows-x64",
}


def stage(assets: Path, packages: Path, license_file: Path) -> None:
    for platform, target in PLATFORMS.items():
        archive = assets / f"ck-aft-{target}.zip"
        with ZipFile(archive) as contents:
            found = [name for name in contents.namelist() if NOTICE_IN_ZIP.fullmatch(name)]
            if not found:
                raise ValueError(f"{archive} has no {NOTICE}")
            if len(found) > 1:
                raise ValueError(f"{archive} has more than one {NOTICE}")
            notice = contents.read(found[0])
        if not notice.strip():
            raise ValueError(f"{archive}: {NOTICE} is empty")
        (packages / platform / NOTICE).write_bytes(notice)
        shutil.copyfile(license_file, packages / platform / "LICENSE")
        print(f"{platform}: {NOTICE} from {archive.name}, and LICENSE")


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("assets", type=Path, help="folder with the release's ck-aft-*.zip files")
    args = parser.parse_args()
    try:
        stage(args.assets, root / "packages/npm", root / "LICENSE")
    except (BadZipFile, OSError, ValueError) as error:
        parser.exit(1, f"npm notices: {error}\n")


if __name__ == "__main__":
    main()
