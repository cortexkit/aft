#!/usr/bin/env python3
"""Run each refresh and cold comparison in a fresh Linux test process."""

import argparse
import json
import os
import shutil
import subprocess
from pathlib import Path


def copy_store(source, target):
    subprocess.run(["cp", "-a", "--reflink=auto", source, target], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--owners", action="store_true", help="trace owner labels; skip the cold comparisons")
    args = parser.parse_args()
    fixture = args.fixture.resolve()
    root = fixture / "checkout"
    metadata = json.loads((fixture / "fixtures.json").read_text())
    probe = [args.binary.resolve(), "--ignored", "--nocapture", "--exact",
             "data_layer::checkout::refresh_cost_measure::dispatch::measure_dispatch_refresh"]

    def run(operation, store, label, paths=None):
        env = dict(os.environ, AFT_REFRESH_ROOT=str(root), AFT_REFRESH_STORE=str(store),
                   AFT_REFRESH_THREADS=str(metadata["threads"]), AFT_REFRESH_OPERATION=operation)
        if paths is not None:
            env["AFT_REFRESH_PATHS"] = str(paths)
        if args.owners and operation == "refresh":
            env["AFT_REFRESH_TRACE_OWNERS"] = "1"
        log = fixture / f"{label}.log"
        print(f"Starting {label}; deadline 1500 s", flush=True)
        with log.open("wb") as stream:
            child = subprocess.Popen(probe, env=env, stdout=stream, stderr=subprocess.STDOUT)
            for _ in range(25):
                try:
                    status = child.wait(timeout=60)
                    break
                except subprocess.TimeoutExpired:
                    print(f"Still running {label}", flush=True)
            else:
                child.kill()
                child.wait()
                raise TimeoutError(f"{label} passed its deadline; see {log}")
        text = log.read_text()
        print(text, flush=True)
        if status != 0 or "1 passed" not in text or f"DISPATCH {operation}:" not in text:
            raise RuntimeError(f"{label} failed; see {log}")

    def git(*args):
        subprocess.run(["git", "-C", root, *args], check=True, timeout=600)

    for kind, revision in (("baseline", metadata["baseline"]), ("switch_start", metadata["switch_start"])):
        cases = [name for name in metadata["cases"] if (name == "switch") == (kind == "switch_start")]
        if not cases:
            continue
        initial = fixture / kind
        git("checkout", "-qf", "--detach", revision)
        run("baseline", initial, kind)
        for name in cases:
            git("checkout", "-qf", "--detach", revision)
            git("reset", "-q", "--hard", revision)
            if name == "switch":
                git("checkout", "-qf", "--detach", metadata["switch_end"])
            else:
                git("apply", str(fixture / f"{name}.patch"))
            for operation in ("refresh",) if args.owners else ("refresh", "cold"):
                label = f"{name}-{operation}"
                store = fixture / label
                copy_store(initial, store)
                run(operation, store, label, fixture / f"{name}.paths")
                shutil.rmtree(store)
        shutil.rmtree(initial)


if __name__ == "__main__":
    main()
