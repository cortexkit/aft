#!/usr/bin/env python3
"""Compare ranked search rows and file/parse work on the same checkout.

Build `cargo build --locked --profile stage -j 2 -p aft-tools --example search_once_replay`
in the candidate. Copy only its example source to the reference checkout and
build there with a separate target directory. Pass both example binaries to
this script. The real-question file is private; only sample positions, field
names and aggregate counters are printed. The release search-quality gate is
separate: this additional replay disables semantic search in both processes.
"""

import argparse
import json
import math
import os
from pathlib import Path
import random
import statistics
import subprocess
import sys
import tempfile


METRICS = ("elapsed_ms", "files_read", "bytes_read", "repeats", "parses", "parse_ms")


class Replay:
    def __init__(self, binary, root, storage):
        self.proc = subprocess.Popen(
            [binary, root, storage], cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            text=True,
        )

    def __enter__(self):
        try:
            if self.receive() != {"ready": True}:
                raise RuntimeError("replay did not report readiness")
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise
        return self

    def __exit__(self, *_):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()

    def receive(self):
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"replay stopped with exit {self.proc.wait()}")
        return json.loads(line)

    def search(self, index, query, top_k):
        print(json.dumps({"query": query, "top_k": top_k}), file=self.proc.stdin, flush=True)
        data = self.receive()
        if not data["success"] or not isinstance(data["rows"], list):
            raise RuntimeError(f"query line {index}: search did not return rows ({data['code']})")
        return data


def progress(label, count, total):
    if count % 25 == 0 or count == total:
        print(f"{label}: {count}/{total}", file=sys.stderr, flush=True)


def row_difference(before, after):
    for i, (left, right) in enumerate(zip(before, after), 1):
        if left != right:
            keys = sorted(key for key in left.keys() | right.keys() if key not in left or key not in right or left[key] != right[key])
            return {"rank": i, "fields": keys}
    if len(before) != len(after):
        return {"rows_before": len(before), "rows_after": len(after)}
    return None


def parity(options, sample, work):
    differences = []
    with Replay(options.before, options.root, work / "before-parity") as before, Replay(
        options.after, options.root, work / "after-parity"
    ) as after:
        for count, (line, query) in enumerate(sample, 1):
            left = before.search(line, query, options.top_k)["rows"]
            right = after.search(line, query, options.top_k)["rows"]
            if options.order_only:
                left = [{"file": row["file"]} for row in left]
                right = [{"file": row["file"]} for row in right]
            if difference := row_difference(left, right):
                differences.append({"line": line, **difference})
            progress("strict row parity", count, len(sample))
    return {"queries": len(sample), "order_only": options.order_only, "different_queries": len(differences), "differences": differences}


def checkout_files(root):
    result = subprocess.run(["git", "ls-files", "-z"], cwd=root, check=True, stdout=subprocess.PIPE)
    return [path for raw in result.stdout.split(b"\0") if raw and (path := root / os.fsdecode(raw)).is_file() and not path.is_symlink()]


def prepare_cache(files, cold):
    for path in files:
        with path.open("rb", buffering=0) as source:
            if cold:
                # Advisory on Linux, and deliberately scoped to the corpus,
                # not a privileged global cache drop on a shared server.
                os.posix_fadvise(source.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            else:
                while source.read(1024 * 1024):
                    pass


def summarize(samples):
    return {
        metric: {
            "median": round(statistics.median(values), 3),
            "p95": round(values[math.ceil(0.95 * len(values)) - 1], 3),
        }
        for metric in METRICS
        if (values := sorted(sample[metric] for sample in samples))
    }


def measure(options, sample, work):
    if not hasattr(os, "posix_fadvise"):
        raise RuntimeError("the cold-cache trial requires Linux posix_fadvise")
    files = checkout_files(options.root)
    if not files:
        raise RuntimeError("the benchmark root must have a Git file inventory")
    results = {"tracked_regular_files": len(files), "queries_per_trial": len(sample)}
    inventory = subprocess.run(
        [options.after, options.root, "--inventory"],
        input=b"\0".join(os.fsencode(path.relative_to(options.root)) for path in files),
        stdout=subprocess.PIPE, check=True,
    )
    results.update(json.loads(inventory.stdout))
    for condition in ("cold-advised", "warm"):
        cold = condition == "cold-advised"
        results[condition] = {}
        for label, binary in (("before", options.before), ("after", options.after)):
            samples = []
            with Replay(binary, options.root, work / f"{label}-{condition}") as client:
                if not cold:
                    prepare_cache(files, cold=False)
                for count, (line, query) in enumerate(sample, 1):
                    if cold:
                        prepare_cache(files, cold=True)
                    samples.append(client.search(line, query, options.top_k))
                    progress(f"{label} {condition}", count, len(sample))
            results[condition][label] = summarize(samples)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after", "root", "queries", "work", "out"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--sample", type=int, default=1000, help="parity replay count, 0 to skip")
    parser.add_argument("--perf", type=int, default=0, help="questions per cold/warm trial, 0 to skip")
    parser.add_argument("--seed", type=int, default=6897)
    parser.add_argument("--top-k", type=int, default=10)
    parser.add_argument("--order-only", action="store_true", help="compare only ranked paths, for a size-limit control binary")
    options = parser.parse_args()
    for name in ("before", "after", "root", "queries", "work", "out"):
        setattr(options, name, getattr(options, name).resolve())
    if min(options.sample, options.perf) < 0 or not max(options.sample, options.perf):
        parser.error("request a positive parity sample or performance sample")
    questions = [(i, s) for i, s in enumerate(options.queries.read_text(encoding="utf-8").splitlines(), 1) if s.strip()]
    n = max(options.sample, options.perf)
    if n > len(questions):
        parser.error(f"asked for {n} queries, but only {len(questions)} are available")
    random.Random(options.seed).shuffle(questions)
    sample = questions[:n]
    options.work.mkdir(parents=True, exist_ok=True)
    report = {"seed": options.seed, "top_k": options.top_k, "semantic": False}
    with tempfile.TemporaryDirectory(dir=options.work) as folder:
        work = Path(folder)
        if options.sample:
            report["parity"] = parity(options, sample[:options.sample], work)
        if options.perf:
            report["performance"] = measure(options, sample[:options.perf], work)
    options.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, sort_keys=True))
    return int(bool(report.get("parity", {}).get("different_queries")))


if __name__ == "__main__":
    sys.exit(main())
