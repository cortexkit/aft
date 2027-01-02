#!/usr/bin/env python3
"""Checks that the AFT program in a finished macOS app reads scans and iPhone pictures.

Apple's picture and text libraries behave differently in an app than in a
program of its own: AFT's closed reader once crashed only there, so every scanned
page came back empty from a signed app whose tests had all passed.

Apple's text recognition can't run on a virtual Mac, such as GitHub's, so scanned pages
are only tried on a real one. Run this by hand on a real Mac before a release.

Usage: check-mac-app-pictures.py <app>/Contents/MacOS/ck-aft
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time

FILES = Path(__file__).resolve().parent.parent / "crates/aft-documents/tests"
WORDS = "Betrag 8732 Euro"
# The first use of Apple's text recognition on a computer loads its model.
SECONDS = 240


def main():
    program = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="aft-app-pictures-") as base:
        base = Path(base).resolve()
        project = base / "project"
        project.mkdir()
        shutil.copyfile(FILES / "files/scans.pdf", project / "scans.pdf")
        shutil.copyfile(FILES / "fixtures/heic/card.heic", project / "card.heic")
        environment = dict(
            os.environ,
            AFT_CACHE_DIR=str(base / "cache"),
            AFT_STORAGE_DIR=str(base / "storage"),
            GIT_CEILING_DIRECTORIES=str(base),
        )
        aft = subprocess.Popen(
            [str(program)],
            cwd=project,
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
        )

        # An app that hangs never answers, so end it: reading its output then stops
        # and the check can say which answer didn't come.
        watchdog = threading.Timer(SECONDS + 60, aft.kill)
        watchdog.daemon = True
        watchdog.start()

        def ask(command, **members):
            aft.stdin.write(json.dumps({**members, "command": command, "id": command}) + "\n")
            aft.stdin.flush()
            for line in aft.stdout:
                reply = json.loads(line)
                if reply.get("id") == command:
                    return reply
            sys.exit(f"AFT ended without an answer to {command}")

        try:
            indexes = {"trigram": False, "semantic": False, "callgraph": False}
            settings = {"indexes": indexes, "documents": {"scans": True}}
            tier = {"tier": "user", "source": str(base / "aft.jsonc"), "doc": json.dumps(settings)}
            configured = ask(
                "configure", harness="opencode", project_root=str(project), config=[tier]
            )
            if not configured.get("success"):
                sys.exit(f"AFT refused its settings: {configured}")
            picture = ask("read", file=str(project / "card.heic"), vision_capability=False)
            if len(picture.get("attachments", [])) != 1:
                sys.exit(f"The app can't read an iPhone picture: {picture}")
            asked = ["/usr/sbin/sysctl", "-n", "kern.hv_vmm_present"]
            if subprocess.check_output(asked, text=True).strip() == "1":
                print("The app reads iPhone pictures.")
                print("Scanned pages not tried: a virtual Mac can't recognise text.")
                return
            end = time.monotonic() + SECONDS
            while True:
                pages = ask("read", file=str(project / "scans.pdf"), vision_capability=False)
                if WORDS in pages.get("content", ""):
                    break
                if time.monotonic() > end:
                    sys.exit(f"The app can't read scanned pages: {pages}")
                time.sleep(2)
        finally:
            watchdog.cancel()
            aft.kill()
            aft.wait()
    print("The app reads scanned pages and iPhone pictures.")
    if "AC Power" not in subprocess.check_output(["/usr/bin/pmset", "-g", "ps"], text=True):
        sys.exit("Connect this Mac to power: on battery AFT reads no scans in the background.")
    # A separate folder and cache ensure that the read above cannot supply
    # wording that should have come from the background reader.
    sys.exit(subprocess.run(
        [sys.executable, str(Path(__file__).with_name("check-background-scans.py")), str(program)]
    ).returncode)


if __name__ == "__main__":
    main()
