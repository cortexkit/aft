#!/usr/bin/env python3
"""Check that a shipped AFT reads scanned pages in the background.

Usage: check-background-scans.py <program>
Exit 75 means a download failed; the release workflow retries only that failure.
"""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

FIXTURE = Path(__file__).resolve().parent.parent / "crates/aft-documents/tests/files/scans.pdf"
NUMBERS = r"\b(?:8732|2436|7352|1254|3107|4502)\b"
SECONDS = 235
DOWNLOAD_FAILED = 75


def environment(base):
    home = base / "home"
    # Keep platform essentials and network configuration, not settings, Git
    # or daemon overrides from whatever launched the check.
    keep = {
        "PATH", "LANG", "LC_ALL", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC",
        "PATHEXT", "OS", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
        "SSL_CERT_FILE", "SSL_CERT_DIR",
    }
    paths = {
        "AFT_CACHE_DIR": base / "cache",
        "AFT_STORAGE_DIR": base / "storage",
        "HOME": home,
        "USERPROFILE": home,
        "APPDATA": home / "roaming",
        "LOCALAPPDATA": home / "local",
        "XDG_CONFIG_HOME": home / "config",
        "XDG_CACHE_HOME": home / "cache",
        "XDG_DATA_HOME": home / "data",
        "XDG_RUNTIME_DIR": home / "run",
        "XDG_STATE_HOME": home / "state",
        "TMPDIR": base,
        "TMP": base,
        "TEMP": base,
    }
    for path in paths.values():
        path.mkdir(mode=0o700, parents=True, exist_ok=True)
    return dict(
        {key: value for key, value in os.environ.items() if key.upper() in keep},
        **{key: str(path) for key, path in paths.items()},
        GIT_CEILING_DIRECTORIES=str(base),
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        RUST_LOG="info",
    )


def download_failed(log):
    runtime = models = False
    for line in log.splitlines():
        if "The document reader failed while drawing a scanned page" in line:
            return False
        if "ONNX Runtime install failed" in line:
            runtime = any(reason in line for reason in (
                "ONNX Runtime HTTP request failed",
                "ONNX Runtime HTTP request timed out",
                "ONNX Runtime download returned HTTP",
            ))
        elif "ONNX Runtime installed" in line:
            runtime = False
        elif "The scan-reading model download failed" in line:
            models = True
        elif "The scan-reading model download finished" in line:
            models = False
    return runtime or models


def check(aft, base, project):
    def ask(command, **members):
        aft.stdin.write(json.dumps({**members, "command": command, "id": command}) + "\n")
        aft.stdin.flush()
        for line in aft.stdout:
            reply = json.loads(line)
            if reply.get("id") == command:
                if not reply.get("success"):
                    raise RuntimeError(f"AFT refused {command}: {reply}")
                return reply
        raise RuntimeError(f"AFT ended or timed out without an answer to {command}")

    end = time.monotonic() + SECONDS
    settings = {
        "indexes": {"trigram": True, "semantic": False, "callgraph": False},
        "documents": {"scans": True},
    }
    tier = {"tier": "user", "source": str(base / "aft.jsonc"), "doc": json.dumps(settings)}
    ask("configure", harness="opencode", project_root=str(project), config=[tier])
    print("Waiting for AFT to read scans.pdf in the background.", flush=True)
    while time.monotonic() < end:
        time.sleep(min(10, max(0, end - time.monotonic())))
        # Only grep: read, outline or zoom could read the pages themselves.
        reply = ask("grep", pattern=NUMBERS, path=str(project))
        numbers = {
            row["match_text"] for row in reply.get("matches", [])
            if row.get("place", "").endswith(", scan") and re.fullmatch(NUMBERS, row.get("match_text", ""))
        }
        if len(numbers) >= 5:
            print(f"AFT found scan text in the background: {', '.join(sorted(numbers))}.")
            return True
        print(f"Found {len(numbers)} of 5 required numbers so far.", flush=True)
    return False


def remove(folder, seconds=30):
    """Delete the check's folder. On Windows, AFT's document reader ends a moment
    after AFT and holds the runtime's library until then. A reader that stays is
    a fault of AFT, so that fails the check."""
    end = time.monotonic() + seconds
    while folder.exists():
        try:
            shutil.rmtree(folder)
        except OSError as error:
            if time.monotonic() >= end:
                sys.exit(f"Something of AFT still uses the check's folder {seconds} seconds after AFT ended: {error}")
            time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description="Check background scan reading with the shipped AFT binary.")
    parser.add_argument("program", type=Path, help="path to the built AFT executable")
    program = parser.parse_args().program.resolve()
    base = Path(tempfile.mkdtemp(prefix="aft-background-scans-")).resolve()
    try:
        project = base / "project"
        project.mkdir()
        shutil.copyfile(FIXTURE, project / "scans.pdf")
        log_path = base / "aft.stderr"
        with log_path.open("w", encoding="utf-8") as stderr, subprocess.Popen(
            [str(program)],
            cwd=project,
            env=environment(base),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            text=True,
            encoding="utf-8",
        ) as aft:
            # If AFT never answers, kill it so reading its pipe stops.
            watchdog = threading.Timer(SECONDS + 5, aft.kill)
            watchdog.daemon = True
            watchdog.start()
            try:
                found = check(aft, base, project)
            finally:
                watchdog.cancel()
                aft.kill()
                aft.wait()
        if found:
            return 0
        log = log_path.read_text(encoding="utf-8", errors="replace")
        if download_failed(log):
            print("AFT couldn't download the runtime or models it needs to read scans.", file=sys.stderr)
            return DOWNLOAD_FAILED
        print("AFT didn't find the expected numbers in the background within four minutes.", file=sys.stderr)
        for line in log.splitlines():
            if "The document reader failed while drawing a scanned page" in line:
                print(line, file=sys.stderr)
        return 1
    except (OSError, ValueError, RuntimeError) as error:
        print(f"Background scan check failed: {error}", file=sys.stderr)
        return 1
    finally:
        remove(base)


if __name__ == "__main__":
    sys.exit(main())
