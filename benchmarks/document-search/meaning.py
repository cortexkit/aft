#!/usr/bin/env python3
"""Measure AFT's public document search; export candidates for engine reranking."""

import argparse
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import nullcontext
import json
import math
import os
from pathlib import Path
import random
import statistics
import tempfile
import time
import unicodedata

from meaning_host import bridge
from quality import LANGUAGES, aft, docx, rows


def load(dataset, language):
    questions = {}
    for ident, text, question in rows(dataset, language):
        ident = str(ident)
        if ident in questions:
            raise ValueError(f"duplicate question id in {dataset}/{language}: {ident}")
        questions[ident] = (unicodedata.normalize("NFC", " ".join(text.split())), question)
    return questions


def corpus(project, paragraphs):
    paragraphs = sorted(set(paragraphs))
    random.Random(2026).shuffle(paragraphs)
    known = {}
    for offset in range(0, len(paragraphs), 4):
        chunk = paragraphs[offset:offset + 4]
        number = offset // 4
        file = f"entry-{number:04d}"
        if number % 3 == 0:
            file += ".docx"
            docx(project / file, chunk)
            lines = range(1, len(chunk) + 1)
        else:
            file += ".txt" if number % 3 == 1 else ".md"
            (project / file).write_text("\n\n".join(chunk) + "\n", encoding="utf-8")
            lines = range(1, 2 * len(chunk), 2)
        for line, text in zip(lines, chunk):
            known[text] = (file, line)
    (project / "convert.py").write_text("def convert_measurement(value):\n    return value * 1000\n")
    return known


def coverage(call, total, wait, label=None):
    start = time.monotonic()
    announced = start
    while True:
        status = call("tool_call", name="status", session_id="document-measurement", arguments={})
        progress = status.get("data_store", {}).get("document_meaning") or {}
        if progress.get("ready", 0) >= total:
            return time.monotonic() - start
        now = time.monotonic()
        if now >= announced:
            prefix = f"{label}: " if label else ""
            print(f"{prefix}fill {progress.get('ready', 0)}/{total}: {progress.get('cause') or 'in progress'}", flush=True)
            announced = now + 30
        if now > start + wait:
            raise RuntimeError(f"document fill did not finish: {progress}")
        time.sleep(1)


def settings(connection):
    return {"indexes": {"trigram": True, "semantic": False, "callgraph": False},
            "semantic": {"backend": "synapse", "documents": "on_device", "timeout_ms": 60000},
            "subc": {"connection_file": str(connection)}}


def address(row):
    return [Path(row["file"]).name, row.get("first_line", row.get("start_line")),
            row.get("last_line", row.get("end_line"))]


def evaluate(args, root, connection, dataset, target, catalog, pairs, trials):
    project = root / "project"
    project.mkdir()
    questions = catalog[target]
    paragraphs = sorted({text for text, _ in questions.values()})
    if args.holdout:
        absent = set(random.Random(61).sample(paragraphs, max(1, round(len(paragraphs) * args.holdout))))
    else:
        absent = set()
    known = corpus(project, (text for text in paragraphs if text not in absent))
    total = sum(path.suffix != ".py" for path in project.iterdir())
    env = {**os.environ, "AFT_MEASURE_DOCUMENT_SEARCH": "1"}
    with aft(args.binary, project, root / "storage", settings(connection), env) as call:
        seconds = coverage(call, total, args.wait)
        print(f"{dataset}/{target}: {total} documents prepared in {seconds:.1f}s", flush=True)
        for source in args.language:
            ids = sorted(questions.keys() & catalog[source].keys())
            limit = args.limit
            if source != target and args.cross_limit is not None:
                limit = args.cross_limit if limit is None else min(limit, args.cross_limit)
            if limit is not None:
                random.Random(31).shuffle(ids)
                ids = ids[:limit]
            for serial, ident in enumerate(ids, 1):
                text, _ = questions[ident]
                question = catalog[source][ident][1]
                trial_id = f"{args.run_id}:{dataset}:{source}:{target}:{ident}"
                started = time.monotonic()
                reply = call("tool_call", name="search", session_id="document-measurement",
                             arguments={"query": question, "topK": 20})
                latency = (time.monotonic() - started) * 1000
                if any(reply.get(key) for key in ("documents_pending", "documents_unreadable", "document_walk_incomplete")):
                    raise RuntimeError(f"incomplete document scan in {trial_id}")
                measurement = reply.get("document_measurement", {})
                document_rows = [row for row in reply.get("results", []) if row.get("lane") == "document"]
                results = [address(row) for row in document_rows]
                exact = [address(row) for row in document_rows if row.get("exact")]
                coords = [address(row) for row in measurement.get("addresses", [])]
                words = [address(row) for row in measurement["words"]] if "words" in measurement else None
                if coords:
                    pairs.write(json.dumps({"id": trial_id, "query": question,
                                            "candidates": measurement["candidates"]}, ensure_ascii=False) + "\n")
                trials.write(json.dumps({"id": trial_id, "dataset": dataset, "source": source,
                                         "target": target, "answer": known.get(text), "result": results, "exact": exact,
                                         "candidates": coords, "words": words, "best_cosine": measurement.get("best_cosine"),
                                         "before_ranking_ms": measurement.get("before_ranking_ms"),
                                         "ms": latency}, ensure_ascii=False) + "\n")
                if serial % 200 == 0:
                    print(f"{dataset}/{source}->{target}: {serial}/{len(ids)} questions", flush=True)


def read_lines(path):
    with path.open(encoding="utf-8") as source:
        return [json.loads(line) for line in source if line.strip()]


def score(trials, ranked):
    stats = defaultdict(Counter)
    times, retrieval_times, present, absent = [], [], [], []
    for row in trials:
        times.append(row["ms"])
        if row.get("before_ranking_ms") is not None:
            retrieval_times.append(row["before_ranking_ms"])
        answer = row["answer"]
        best = row["best_cosine"]
        if best is not None:
            (present if answer else absent).append(best)
        if not answer:
            continue
        file, line = answer
        def good(hit):
            return hit[0] == file and hit[1] <= line <= hit[2]
        actual = row["result"]
        candidates = row["candidates"]
        exact = row["exact"]
        key = (row["source"], row["target"])
        stat = stats[key]
        stat["questions"] += 1
        stat["first"] += bool(actual and good(actual[0]))
        stat["five"] += any(map(good, actual[:5]))
        if (words := row.get("words")) is not None:
            stat["word_questions"] += 1
            stat["word_first"] += bool(words and good(words[0]))
            stat["word_five"] += any(map(good, words[:5]))
        if row["id"] in ranked or not candidates:
            scores = ranked.get(row["id"], [])
            if len(scores) != len(candidates) or not all(map(math.isfinite, scores)):
                raise ValueError(f"invalid ranking scores for {row['id']}")
            reranked = (exact + [coords for _, coords in sorted(zip(scores, candidates), key=lambda pair: -pair[0])]
                        if candidates else actual)
            stat["ranked_questions"] += 1
            stat["ranked_first"] += bool(reranked and good(reranked[0]))
            stat["ranked_five"] += any(map(good, reranked[:5]))
    for (source, target), stat in sorted(stats.items()):
        def report(first, five, count):
            return f"{stat[first] / count:.1%} first, {stat[five] / count:.1%} top five ({count} questions)"
        output = "words + meaning: " + report("first", "five", stat["questions"])
        if stat["word_questions"]:
            output = "words: " + report("word_first", "word_five", stat["word_questions"]) + "; " + output
        if ranked and stat["ranked_questions"]:
            output += "; ranked: " + report("ranked_first", "ranked_five", stat["ranked_questions"])
        print(f"{source}->{target}: {output}")
    if times:
        print(f"Public search: p50 {statistics.median(times):.1f} ms, p95 {sorted(times)[int(0.95 * (len(times) - 1))]:.1f} ms")
    if retrieval_times:
        p95 = sorted(retrieval_times)[int(0.95 * (len(retrieval_times) - 1))]
        print(f"Before ranking: p50 {statistics.median(retrieval_times):.1f} ms, p95 {p95:.1f} ms ({len(retrieval_times)} questions)")
    if absent and present:
        values = sorted(set(present + absent))
        floor = max(values, key=lambda score: (sum(value >= score for value in present) / len(present)
                                               + sum(value < score for value in absent) / len(absent)))
        print(f"Suggested cosine floor {floor:.6f}: {sum(v < floor for v in absent)}/{len(absent)} held-out answers flagged; "
              f"{sum(v < floor for v in present)}/{len(present)} present answers flagged. Validate on a separate holdout before using it.")


def latency(args, root, connection):
    project = root / "large-folder"
    project.mkdir()
    count = args.latency_passages
    per_file = 100
    file_count = (count + per_file - 1) // per_file
    storage = root / "latency-store"
    env = {**os.environ, "AFT_MEASURE_DOCUMENT_SEARCH": "1"}
    folders = [project]
    if args.fill_shards > 1:
        folders = [root / f"shard-{i}" for i in range(min(args.fill_shards, file_count))]
        for folder in folders:
            folder.mkdir()
    totals = Counter()
    sentence = "The tenant may move out before the lease ends after submitting written notice. "
    for offset in range(0, count, per_file):
        file_number = offset // per_file
        folder = folders[file_number % len(folders)]
        paragraphs = [f"Clause {i + 1}. " + sentence * 14 for i in range(offset, min(offset + per_file, count))]
        (folder / f"lease-{file_number:04d}.txt").write_text("\n\n".join(paragraphs), encoding="utf-8")
        totals[folder] += 1
    if len(folders) > 1:
        def fill(folder):
            with aft(args.binary, folder, storage, settings(connection), env) as call:
                return coverage(call, totals[folder], args.wait, label=folder.name)

        started = time.monotonic()
        with ThreadPoolExecutor(max_workers=len(folders)) as pool:
            list(pool.map(fill, folders))
        elapsed = time.monotonic() - started
        print(f"Prepared {count:,} passages across {len(folders)} folders in {elapsed:.1f} seconds", flush=True)
        for folder in folders:
            for path in folder.iterdir():
                path.rename(project / path.name)
    with aft(args.binary, project, storage, settings(connection), env) as call:
        filled = coverage(call, file_count, args.wait)
        operation = "Joined the prepared vectors for" if len(folders) > 1 else "Prepared"
        print(f"{operation} {count:,} passages in one folder in {filled:.1f} seconds", flush=True)
        times = []
        missed = 0
        for question in ("What if I terminate my tenancy early?",
                         "Was passiert, wenn ich den Vertrag vorzeitig kündige?",
                         "How much notice is required before I can leave?"):
            started = time.monotonic()
            reply = call("tool_call", name="search", session_id="document-measurement", arguments={"query": question, "topK": 5})
            wall = (time.monotonic() - started) * 1000
            measured = reply.get("document_measurement", {}).get("before_ranking_ms")
            if measured is None:
                missed += 1
                print(f"Search: no before-ranking measurement; {wall:.1f} ms end to end; "
                      f"documents pending: {reply.get('documents_pending', 0)}", flush=True)
                continue
            times.append(measured)
            incomplete = reply.get("complete") is False or any(
                reply.get(key) for key in ("documents_pending", "documents_unreadable", "document_walk_incomplete"))
            print(f"Search: {measured:.1f} ms before ranking; {wall:.1f} ms end to end; complete: {not incomplete}", flush=True)
        if times:
            print(f"Median before ranking: {statistics.median(times):.1f} ms")
        if missed:
            raise RuntimeError(f"{missed} document questions returned no before-ranking measurement")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/stage/aft"))
    parser.add_argument("--bridge", type=Path, default=Path("target/stage/examples/document-search-bridge"))
    engine = parser.add_mutually_exclusive_group()
    engine.add_argument("--host-dir", type=Path, help="directory containing the supplied local engine host and assets")
    engine.add_argument("--connection", type=Path, help="connection to an already-running CortexKit service")
    parser.add_argument("--workdir", type=Path, default=Path(tempfile.gettempdir()))
    parser.add_argument("--engine-scratch", type=Path, help="reuse downloaded models and keep engine scratch here")
    parser.add_argument("--workers", type=int, default=1)
    parser.add_argument("--dataset", nargs="+", choices=["XQuAD", "Belebele"], default=["XQuAD", "Belebele"])
    parser.add_argument("--language", nargs="+", choices=list(LANGUAGES), default=list(LANGUAGES))
    parser.add_argument("--target", nargs="+", choices=list(LANGUAGES), default=list(LANGUAGES))
    parser.add_argument("--limit", type=int, help="maximum questions for each source and target language pair")
    parser.add_argument("--cross-limit", type=int, help="limit only cross-language pairs, per dataset and direction")
    parser.add_argument("--holdout", type=float, default=0, help="fraction of answer passages to omit for calibration")
    parser.add_argument("--latency-passages", type=int, help="measure fill and search on a synthetic folder of this size")
    parser.add_argument("--fill-shards", type=int, default=1, help="prepare independent folders before joining for the latency run")
    parser.add_argument("--wait", type=float, default=3600, help="maximum seconds to wait for each folder to be prepared")
    parser.add_argument("--run-id", help="unique namespace for all comparisons in this run")
    parser.add_argument("--pairs", type=Path, default=Path("document-rank-pairs.jsonl"))
    parser.add_argument("--trials", type=Path, default=Path("document-search-trials.jsonl"))
    parser.add_argument("--scores", type=Path, help="score the saved trials with SYNAPSE's returned rankings")
    args = parser.parse_args()
    if args.cross_limit is not None and args.cross_limit < 0:
        parser.error("--cross-limit must be nonnegative")
    if args.scores:
        ranking = {}
        for row in read_lines(args.scores):
            if row["id"] in ranking:
                parser.error(f"duplicate ranking id: {row['id']}")
            ranking[row["id"]] = row["scores"]
        score(read_lines(args.trials), ranking)
        return
    if not (args.host_dir or args.connection):
        parser.error("measurement requires --host-dir or --connection")
    if args.latency_passages is None and not args.run_id:
        parser.error("ranking export requires a unique --run-id")
    if args.workers < 1 or not 0 <= args.holdout < 1 or args.limit is not None and args.limit < 1:
        parser.error("workers and limit must be positive; holdout must be in [0, 1)")
    workdir = args.workdir.resolve(strict=True)
    if any((parent / ".git").exists() for parent in (workdir, *workdir.parents)):
        parser.error("put the corpus outside Git so AFT can prepare it")
    args.binary = args.binary.resolve(strict=True)
    if args.latency_passages is not None and not 0 < args.latency_passages <= 300000:
        parser.error("passage count must be in [1, 300000]")
    if not 1 <= args.fill_shards <= 16 or (args.fill_shards > 1 and not args.latency_passages):
        parser.error("--fill-shards requires a latency run and must be in [1, 16]")
    with tempfile.TemporaryDirectory(prefix="aft-document-meaning-", dir=workdir) as temporary:
        root = Path(temporary)
        scratch = (args.engine_scratch or root / "host").resolve()
        scratch.mkdir(parents=True, exist_ok=True)
        connector = (bridge(args.bridge.resolve(strict=True), args.host_dir.resolve(strict=True), scratch, args.workers)
                     if args.host_dir else nullcontext(args.connection.resolve(strict=True)))
        if args.latency_passages:
            with connector as connection:
                latency(args, root, connection)
            return
        with connector as connection, args.pairs.open("x", encoding="utf-8", buffering=1) as pairs, \
                args.trials.open("x", encoding="utf-8", buffering=1) as trials:
            for dataset in args.dataset:
                catalogs = {language: load(dataset, language) for language in sorted(set(args.language + args.target))}
                for target in args.target:
                    folder = root / f"{dataset}-{target}"
                    folder.mkdir()
                    evaluate(args, folder, connection, dataset, target, catalogs, pairs, trials)
    score(read_lines(args.trials), {})


if __name__ == "__main__":
    main()
