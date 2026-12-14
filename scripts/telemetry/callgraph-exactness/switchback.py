#!/usr/bin/env python3
"""Check a cold switch away, an exact switch back, and a nearby switch back."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import time

from run import compare, island, probe, save


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args]).decode().strip()


def checkout_case(folder, source, a_ref, b_ref):
    root = folder / "checkout"
    root.mkdir()
    git(root, "init", "--quiet")
    git(root, "fetch", "--quiet", "--depth=1", source, a_ref)
    a = git(root, "rev-parse", "FETCH_HEAD^{commit}")
    git(root, "fetch", "--quiet", "--depth=1", source, b_ref)
    b = git(root, "rev-parse", "FETCH_HEAD^{commit}")
    if a == b:
        raise ValueError(f"states must differ: {source} {a}")
    git(root, "checkout", "--quiet", "--detach", a)
    # Keep the query witness across the two Git trees. The near state then
    # advances the A branch by three small commits to the witness file only.
    island(root, 0)
    witness = root / "exactness_gate/aft_switchback.ts"
    for rev in range(1, 4):
        witness.write_text(f"export const aftSwitchbackProof = {rev};\n")
        git(root, "add", "--", str(witness.relative_to(root)))
        git(root, "-c", "user.name=AFT exactness", "-c", "user.email=aft@example.invalid",
            "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", f"Advance witness {rev}")
    near = git(root, "rev-parse", "HEAD")
    return root, a, b, near


def switch(root, folder, rev):
    before = git(root, "rev-parse", "HEAD")
    records = git(root, "diff", "--name-only", "--no-renames", "-z", before, rev)
    changes = folder / f"changes-{before}-{rev}.json"
    save(changes, records.rstrip("\0").split("\0") if records else [])
    start = time.monotonic()
    git(root, "checkout", "--quiet", "--detach", rev)
    return changes, time.monotonic() - start


def refreshed(args, binary, root, folder, name, store, rev, expected):
    changes, edit_seconds = switch(root, folder, rev)
    row = probe(args, binary, "step-refresh", root, store, folder / name, args.threads,
                changes=changes)
    row["edit_seconds"] = edit_seconds
    refresh = row["step"]["refresh"]
    if refresh is None or any(refresh[key] != value for key, value in expected.items()):
        raise ValueError(f"{name} used the wrong refresh path: {refresh}; wanted {expected}")
    return row


def run_case(args, name, source, a_ref, b_ref):
    folder = args.results / name
    folder.mkdir()
    root, a, b, near = checkout_case(folder, source, a_ref, b_ref)
    result = {"a": a, "b": b, "near": near, "runs": [], "completed": False,
              "graph_bytes_only": args.graph_bytes_only}
    runs = result["runs"]
    candidate = args.candidate
    store = folder / "store"
    a_cold = folder / "a-cold"
    a_reference_store = folder / "a-reference-store"
    near_store = folder / "near-store"
    cold_mode, snapshot_mode = (("cold-graph", "snapshot-graph") if args.graph_bytes_only
                                else ("cold-folded", "snapshot-folded"))
    exact = {"cold_build": False, "changed_paths": 0, "resolved": 0, "sites_resolved": 0}

    def discard(*paths):
        if args.discard_artifacts:
            for path in paths:
                shutil.rmtree(path)

    try:
        if name in args.timing_case:
            old_store = folder / "baseline-store"
            for label, rev in (("baseline-a", a), ("baseline-b", b)):
                switch(root, folder, rev)
                runs.append(probe(args, args.baseline, "step-cold", root, old_store,
                                  folder / label, args.threads))
            runs.append(refreshed(args, args.baseline, root, folder, "baseline-back", old_store,
                                  a, {"cold_build": True}))
            discard(old_store)

        switch(root, folder, a)
        runs.append(probe(args, candidate, "step-cold", root, store, folder / "prime-a", args.threads))
        switch(root, folder, b)
        runs.append(probe(args, candidate, "step-cold", root, store, folder / "b-cold", args.threads))
        kept = list((store / "kept").glob("*/graph.seg"))
        if len(kept) != 1:
            raise ValueError(f"expected one kept graph: {kept}")
        result["kept_graph_bytes"] = kept[0].stat().st_size
        result["kept_manifest_bytes"] = (kept[0].parent / "manifest").stat().st_size

        runs.append(refreshed(args, candidate, root, folder, "back", store, a, exact))
        # Use the same physical checkout visit on both sides. Unread text
        # members can carry inode-based keys rather than content hashes.
        runs.append(probe(args, candidate, cold_mode, root, a_reference_store, a_cold, args.threads))
        discard(a_reference_store)
        back = folder / "back-snapshot"
        runs.append(probe(args, candidate, snapshot_mode, root, store, back, args.threads, a_cold))
        compare(a_cold, back, graph_only=args.graph_bytes_only)
        discard(a_cold, back)
        runs.append(refreshed(args, candidate, root, folder, "swap-back-to-b", store, b, exact))
        runs.append(refreshed(args, candidate, root, folder, "back-near", store, near,
                              {"cold_build": False, "changed_paths": 1}))
        near_cold = folder / "near-cold"
        runs.append(probe(args, candidate, cold_mode, root, near_store, near_cold, args.threads))
        discard(near_store)
        near_out = folder / "near-snapshot"
        runs.append(probe(args, candidate, snapshot_mode, root, store, near_out, args.threads, near_cold))
        compare(near_cold, near_out, graph_only=args.graph_bytes_only)
        discard(near_cold, near_out, store)

        result["completed"] = True
    finally:
        if args.discard_artifacts:
            for path in folder.iterdir():
                if path.is_dir():
                    shutil.rmtree(path)
        save(folder / "result.json", result)
        summary = {"case": name, **result}
        summary["runs"] = [
            {"name": Path(row["command"][4]).name, "seconds": row["seconds"],
             "edit_seconds": row.get("edit_seconds"), "step": row.get("step"),
             "health": row.get("health")}
            for row in runs
        ]
        print(json.dumps(summary), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=lambda s: Path(s).resolve())
    parser.add_argument("--baseline", type=lambda s: Path(s).resolve())
    parser.add_argument("--case", nargs=4, action="append", required=True, metavar=("NAME", "SOURCE", "A_REF", "B_REF"))
    parser.add_argument("--timing-case", action="append", default=[])
    parser.add_argument("--results", required=True, type=lambda s: Path(s).resolve())
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--cache-bytes", type=int, default=64 << 20)
    parser.add_argument("--build-cache-bytes", type=int, default=32 << 20)
    parser.add_argument("--spill-bytes", type=int, default=32 << 20)
    parser.add_argument("--sample", type=int, default=3)
    parser.add_argument("--timeout-s", type=int, default=3600)
    parser.add_argument("--discard-artifacts", action="store_true", help="keep summaries but remove stores, checkouts, and compared artifacts")
    parser.add_argument("--graph-bytes-only", action="store_true", help="compare every stored graph artifact without replaying queries or dead-code analysis")
    args = parser.parse_args()
    if args.timing_case and args.baseline is None:
        parser.error("--timing-case requires --baseline")
    args.results.mkdir(parents=True, exist_ok=False)
    failures = []
    for case in args.case:
        try:
            run_case(args, *case)
        except Exception as error:
            failures.append(case[0])
            print(f"SWITCHBACK FAILED: {case[0]}: {error}", flush=True)
    if failures:
        raise SystemExit(f"switch-back exactness failed for: {', '.join(failures)}")
    print("SWITCHBACK EXACTNESS GATES PASSED", flush=True)


if __name__ == "__main__":
    main()
