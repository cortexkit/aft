#!/usr/bin/env python3
"""Verify published grammar assets, optionally exporting the SystemVerilog fixture to CI."""

import argparse
import hashlib
import http.client
import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent


def download(url, size):
    # GitHub's release CDN sometimes returns 5xx or 618 "jwt:expired"
    # for its own signed URL. Retry service failures, not changed assets.
    for attempt in range(3):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                body = response.read(size + 1)
                if len(body) < size:
                    raise urllib.error.ContentTooShortError("short grammar download", body)
                return body
        except urllib.error.HTTPError as error:
            if attempt == 2 or not (error.code >= 500 or error.code == 618):
                raise
        except (OSError, http.client.IncompleteRead):
            if attempt == 2:
                raise
        time.sleep(10)


def verify(entry):
    language = entry["language"]
    pin = json.loads((ROOT / f"grammars/{language}.pin.json").read_text())
    publication = pin["publication"]
    fixture = None
    if language == "luau":
        # The original Luau pin predates the artifact field.
        fixture = (ROOT / "crates/aft/tests/fixtures/grammars" /
                   "56b2a562244e6f35f7b320bce59099126185389df1277a93e450ba4156c0e039.wasm").read_bytes()
        artifact = {"sha256": hashlib.sha256(fixture).hexdigest(), "size": len(fixture)}
    else:
        artifact = pin["artifact"]
    url = (f"https://github.com/{publication['repository']}/releases/download/"
           f"{publication['tag']}/{artifact['sha256']}.wasm")
    for key, expected in (("url", url), ("sha256", artifact["sha256"]),
                          ("size", artifact["size"]), ("extensions", pin["extensions"])):
        if entry[key] != expected:
            raise SystemExit(f"{language}: {key} differs from pin")
    body = download(url, artifact["size"])
    if len(body) != artifact["size"] or hashlib.sha256(body).hexdigest() != artifact["sha256"]:
        raise SystemExit(f"{language}: published grammar size or SHA-256 differs from pin")
    if fixture is not None and body != fixture:
        raise SystemExit(f"{language}: published grammar differs from fixture")
    print(f"Published {language} grammar: SHA-256 and size match")
    return body


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--systemverilog-fixture", action="store_true")
    args = parser.parse_args()
    manifest = json.loads((ROOT / "crates/aft-parse/src/grammar/manifest.json").read_text())
    if args.systemverilog_fixture:
        entry = next(row for row in manifest["grammars"] if row["language"] == "systemverilog")
        body = verify(entry)
        path = Path(os.environ["RUNNER_TEMP"], entry["sha256"] + ".wasm")
        path.write_bytes(body)
        with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
            env.write(f"AFT_TEST_SYSTEMVERILOG_WASM={path}\n")
    else:
        for entry in manifest["grammars"]:
            verify(entry)


if __name__ == "__main__":
    main()
