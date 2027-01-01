#!/usr/bin/env python3
"""Measure public AFT search with synthetic vectors in the real document store."""

import argparse
import json
import math
import os
from pathlib import Path
import queue
import random
import statistics
import tempfile
import time

from meaning import coverage, settings
from meaning_host import local_bridge
from quality import aft


class StandIn:
    def __init__(self):
        rng = random.Random(1351)
        self.vectors = []
        for _ in range(4096):
            raw = [rng.gauss(0, 1) for _ in range(384)]
            norm = math.sqrt(sum(x * x for x in raw))
            self.vectors.append([round(x / norm, 7) for x in raw])
        self.model = {"model_id": "synthetic-text", "fingerprint": "synthetic-384-v1", "task": "embed",
                      "suited_for": ["text"], "state": "ready", "device_class": "cpu",
                      "dims": 384, "recommended_batch": {"rows": 64, "token_budget": 8192}}
        self.batch_rows = 0
        self.query_rows = 0
        self.query_started = None

    def ask(self, method, params):
        if method in {"models.list", "models.catalog"}:
            return {"table_epoch": 1, "models": [self.model]}
        if method not in {"embed.batch", "embed.query"}:
            return {"error": {"code": "unsupported", "message": "unsupported fixture operation"}}
        if method == "embed.batch":
            items = params["items"]
            self.batch_rows += len(items)
        else:
            items = [params]
            self.query_rows += 1
            self.query_started = time.monotonic()
        return {"fingerprint": params["required_fingerprint"], "table_epoch": params["required_epoch"],
                "vectors": [{"id": item["id"], "content_sha256": item["content_sha256"],
                             "vector": self.vectors[int(item["content_sha256"][:8], 16) % len(self.vectors)]}
                            for item in items]}


def make_files(folder, count):
    folder.mkdir()
    repeat = "The tenant may move out before the lease ends after submitting written notice. " * 14
    per_file = 100
    for offset in range(0, count, per_file):
        texts = [f"Clause {i + 1}. " + repeat for i in range(offset, min(offset + per_file, count))]
        (folder / f"lease-{offset // per_file:04d}.txt").write_text("\n\n".join(texts), encoding="utf-8")
    return (count + per_file - 1) // per_file


def memory(pid):
    status = Path(f"/proc/{pid}/status").read_text()
    values = {row.partition(":")[0]: row.partition(":")[2].split()[0]
              for row in status.splitlines() if row.startswith(("VmRSS:", "VmHWM:"))}
    return [int(values[key]) / 1024 for key in ("VmRSS", "VmHWM")]


def summary(values):
    return {"median": round(statistics.median(values), 1),
            "p95": round(sorted(values)[math.ceil(len(values) * .95) - 1], 1)} if values else None


def search(call, query, engine):
    queried = engine.query_rows
    started = time.monotonic()
    reply = call("tool_call", name="search", session_id="document-measurement", arguments={"query": query, "topK": 5})
    wall = (time.monotonic() - started) * 1000
    measurement = reply.get("document_measurement") or {}
    reached_engine = engine.query_rows > queried
    before_embed = (engine.query_started - started) * 1000 if reached_engine else None
    rank_start = measurement.get("before_ranking_ms")
    return {"wall_ms": wall, "before_ranking_ms": measurement.get("before_ranking_ms"),
            "pre_embed_wall_ms": before_embed,
            "embed_to_rank_estimate_ms": max(0, rank_start - before_embed) if rank_start is not None and before_embed is not None else None,
            "query_reached_engine": reached_engine,
            "pending_documents": reply.get("documents_pending"),
            "walk_incomplete": reply.get("document_walk_incomplete"),
            "complete": reply.get("complete")}


def run(args, root):
    project = root / "documents"
    storage = root / "store"
    blank = root / "blank"
    blank.mkdir()
    files = make_files(project, args.passages)
    engine = StandIn()
    engines = queue.Queue()
    engines.put(engine)
    env = {**os.environ, "AFT_MEASURE_DOCUMENT_SEARCH": "1", "RUST_LOG": "warn"}
    cold, warm, resident = [], [], []
    with local_bridge(args.bridge.resolve(strict=True), root, engines) as connection:
        config = settings(connection)
        pids = []
        binary = args.binary.resolve(strict=True)
        with aft(binary, blank, root / "blank-store", config, env, pids.append):
            baseline = memory(pids[-1])
        with aft(binary, project, storage, config, env, pids.append) as call:
            filled = coverage(call, files, args.wait)
            print(f"Prepared {files} files in {filled:.1f} s through AFT; submitted {engine.batch_rows} synthetic vectors", flush=True)
            if engine.batch_rows != args.passages:
                raise RuntimeError(f"Expected {args.passages} real store rows; stand-in saw {engine.batch_rows}")
            segments = list((storage / "document-vectors-v1").rglob("*.seg"))
            print(f"Document vector plane: {len(segments)} segments, {sum(segment.stat().st_size for segment in segments)} bytes", flush=True)
            if not segments:
                raise RuntimeError("no vector segments found in the document plane")
        # A fresh AFT process has not yet handled a query. The machine's page
        # cache is not cleared; time the first query after the index is ready.
        for i in range(args.restarts):
            with aft(binary, project, storage, config, env, pids.append) as call:
                coverage(call, files, 90)
                time.sleep(0.25)
                cold.append(search(call, f"What if I terminate my tenancy early, alternative {args.passages + i + 1}?", engine))
                print("First search:", json.dumps(cold[-1]), flush=True)
                if i == 0:
                    for j in range(args.warm_questions):
                        warm.append(search(call, f"What if I terminate my tenancy early, alternative {args.passages + args.restarts + j + 1}?", engine))
                resident.append(memory(pids[-1]))
        if engine.batch_rows != args.passages:
            raise RuntimeError(f"Reopening the store sent {engine.batch_rows - args.passages} more vectors")
    for label, rows in (("first", cold), ("warm", warm)):
        measured = [row["before_ranking_ms"] for row in rows if row["before_ranking_ms"] is not None]
        print(f"{label}: {len(measured)}/{len(rows)} before-ranking samples; "
              f"before ranking {summary(measured)} ms; wall {summary([row['wall_ms'] for row in rows])} ms; "
              f"walk incomplete {sum(bool(row['walk_incomplete']) for row in rows)}; "
              f"query reached engine {sum(row['query_reached_engine'] for row in rows)}")
        before = [row["pre_embed_wall_ms"] for row in rows if row["pre_embed_wall_ms"] is not None]
        after = [row["embed_to_rank_estimate_ms"] for row in rows if row["embed_to_rank_estimate_ms"] is not None]
        print(f"{label}: pre-embedding wall {summary(before)} ms; estimated embedding-to-rank {summary(after)} ms")
    for name, column in (("RSS", 0), ("peak RSS", 1)):
        print(f"AFT {name} additional MiB against a configured empty folder: {summary([row[column] - baseline[column] for row in resident])}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--bridge", type=Path, required=True)
    parser.add_argument("--passages", type=int, default=100_000)
    parser.add_argument("--restarts", type=int, default=20)
    parser.add_argument("--warm-questions", type=int, default=40)
    parser.add_argument("--wait", type=float, default=600)
    args = parser.parse_args()
    if not 0 < args.passages <= 300_000 or min(args.restarts, args.warm_questions) < 1:
        parser.error("passage count must be in [1, 300000] and question counts must be positive")
    with tempfile.TemporaryDirectory(prefix="aft-document-synthetic-") as temporary:
        run(args, Path(temporary).resolve())


if __name__ == "__main__":
    main()
