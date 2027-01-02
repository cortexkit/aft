#!/usr/bin/env python3
"""Measure the production AFT stdio RPCs over a generated Linux library."""

import argparse
from collections import defaultdict
from itertools import count
import json
import math
import os
from pathlib import Path
import queue
import re
import subprocess
import threading
import time

from build import ADDED, CHANGE, FREQUENT, RARE, email


CLOCK = os.sysconf("SC_CLK_TCK")
FIELDS = ("success", "code", "search_ms", "files_searched", "total_matches", "total_results", "result_count",
          "documents_pending", "documents_unreadable", "documents_over_limit", "document_walk_incomplete",
          "documents_partly_searched", "document_errors", "document_meaning", "complete", "search_index")
READY = re.compile(r"the text of documents is ready.*candidates=(\d+).*cloud_only=(\d+).*over_limit=(\d+).*ms=(\d+)")


def now():
    return time.monotonic()


def milliseconds(seconds):
    return round(seconds * 1000, 2)


def proc_stats(pid):
    base = Path("/proc", str(pid))
    try:
        stat = (base / "stat").read_text().rsplit(")", 1)[1].split()
        status = (base / "status").read_text()
        peak = re.search(r"^VmHWM:\s+(\d+)", status, re.M)
        rss = re.search(r"^VmRSS:\s+(\d+)", status, re.M)
        command = (base / "cmdline").read_bytes().split(b"\0")
        return int(stat[11]) + int(stat[12]), int(peak[1]) if peak else 0, int(rss[1]) if rss else 0, command
    except (OSError, IndexError, ValueError):
        return None


def children(pid):
    tasks = Path("/proc", str(pid), "task")
    try:
        threads = list(tasks.iterdir())
    except OSError:
        return set()
    result = set()
    for thread in threads:
        try:
            result.update(map(int, (thread / "children").read_text().split()))
        except OSError:
            pass
    return result


class Bridge:
    def __init__(self, binary, root, storage, output, label, cpus):
        self.started = now()
        self.storage = storage
        self.root = root
        self.pending = {}
        self.ids = count(1)
        self.lock = threading.Lock()
        self.ended = threading.Event()
        self.fill = queue.Queue()
        self.exit_resources = None
        self.log = (output / f"{label}.log").open("w", encoding="utf-8")
        self.proc = subprocess.Popen(
            [str(binary)], cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace", env={
                **os.environ, "AFT_STORAGE_DIR": str(storage), "RAYON_NUM_THREADS": str(cpus),
                "RUST_LOG": "warn,aft_index::data_layer=info", "NO_COLOR": "1",
                "GIT_CEILING_DIRECTORIES": str(root.parent),
            },
        )
        assert self.proc.stdin is not None and self.proc.stdout is not None and self.proc.stderr is not None
        self.stdin = self.proc.stdin
        self.stdout = self.proc.stdout
        self.stderr = self.proc.stderr
        self.aft = (0, 0, 0)
        self.readers = {}
        self.reader_rss = 0
        self.threads = [threading.Thread(target=target, daemon=True)
                        for target in (self.replies, self.logs, self.sample)]
        for thread in self.threads:
            thread.start()

    def replies(self):
        for line in self.stdout:
            try:
                reply = json.loads(line)
            except json.JSONDecodeError:
                continue
            with self.lock:
                pending = self.pending.get(reply.get("id"))
            if pending is not None:
                pending.put((now(), reply))

    def logs(self):
        for line in self.stderr:
            line = re.sub(r"\x1b\[[0-9;]*m", "", line)
            self.log.write(line)
            if m := READY.search(line):
                self.fill.put({"since_spawn_ms": milliseconds(now() - self.started),
                               **dict(zip(("candidates", "cloud_only", "over_limit", "round_ms"), map(int, m.groups())))})

    def sample(self):
        pid = self.proc.pid
        while not self.ended.is_set():
            if row := proc_stats(pid):
                self.aft = (row[0], row[1], max(self.aft[2], row[2]))
            total_rss = 0
            for child in children(pid):
                row = proc_stats(child)
                if row and b"--aft-document-reader" in row[3]:
                    self.readers[child] = row[:2]
                    total_rss += row[2]
            self.reader_rss = max(self.reader_rss, total_rss)
            self.ended.wait(0.1)

    def resources(self):
        readers = list(self.readers.values())
        return {"aft_cpu_ms": milliseconds(self.aft[0] / CLOCK), "aft_peak_rss_kib": self.aft[1],
                "reader_cpu_sampled_ms": milliseconds(sum(i[0] for i in readers) / CLOCK),
                "reader_peak_one_kib": max((i[1] for i in readers), default=0),
                "reader_peak_concurrent_sampled_kib": self.reader_rss, "readers_seen": len(readers)}

    def call(self, command, **params):
        with self.lock:
            ident = str(next(self.ids))
            response = self.pending[ident] = queue.Queue()
            start = now()
            self.stdin.write(json.dumps({"id": ident, "command": command, **params}) + "\n")
            self.stdin.flush()
        try:
            try:
                at, reply = response.get(timeout=40)
                return milliseconds(at - start), reply
            except queue.Empty as err:
                raise RuntimeError(f"missing {command} reply, AFT exit={self.proc.poll()}") from err
        finally:
            with self.lock:
                self.pending.pop(ident)

    def configure(self, root=None, meaning=False):
        return self.call("configure", project_root=str(root or self.root), harness="opencode", config=[{
            "tier": "user", "doc": json.dumps({"indexes": {"trigram": True, "semantic": meaning, "callgraph": False},
                                                "semantic": {"documents": "on_device" if meaning else "off"},
                                                "documents": {"scans": False}}),
        }])

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.exit_resources = self.resources()
        self.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.ended.set()
        for thread in self.threads:
            thread.join(2)
        self.log.close()


def disk(storage):
    sizes = defaultdict(lambda: {"files": 0, "bytes": 0, "allocated_bytes": 0})
    for folder, _, names in os.walk(storage):
        path = Path(folder)
        for name in names:
            parts = (path / name).relative_to(storage).parts
            if "documents" in parts:
                kind = "document_lists" if "lists" in parts else "document_cache"
            elif name.startswith("aft.db"):
                kind = "aft.db"
            elif "vector" in str(path).lower() or "vector" in name:
                kind = "vectors"
            else:
                kind = "other"
            try:
                stat = (path / name).stat()
            except FileNotFoundError:
                continue
            sizes[kind]["files"] += 1
            sizes[kind]["bytes"] += stat.st_size
            sizes[kind]["allocated_bytes"] += 512 * stat.st_blocks
    return sizes


def compact(wall, reply, include_text):
    fields = {key: reply[key] for key in FIELDS if key in reply}
    rows = reply.get("results", reply.get("matches", []))
    if isinstance(rows, list):
        fields["rows"] = [{key: row[key] for key in ("file", "path", "lane", "place", "line") if key in row}
                          for row in rows[:3] if isinstance(row, dict)]
    if include_text and isinstance(reply.get("text"), str):
        text = reply["text"]
        # All public notices usually follow the displayed rows. Keep both ends
        # for failed replies and cap the artifact size independently of top-k.
        fields["text"] = text if len(text) <= 1400 else text[:450] + "\n…\n" + text[-950:]
    return {"wall_ms": wall, **fields}


def probes(bridge, stop, results):
    commands = [("read", {"file": "probe.rs"}),
                ("grep", {"pattern": "libraryprobe", "include": "*.rs", "max_results": 3}),
                ("bash", {"params": {"command": "printf benchmark", "timeout": 3000}})]

    def run(command, params):
        while not stop.is_set():
            started = now()
            try:
                wall, reply = bridge.call(command, **params)
                results[command].append((wall, reply.get("success") is True, reply.get("code")))
            except (OSError, RuntimeError) as err:
                results[command].append((milliseconds(now() - started), False, str(err)))
            stop.wait(max(0, 1 - (now() - started)))

    threads = [threading.Thread(target=run, args=spec, daemon=True) for spec in commands]
    for thread in threads:
        thread.start()
    return threads


def probe_summary(values):
    results = {}
    for command, rows in values.items():
        times = sorted(wall for wall, success, _ in rows if success)
        errors = [code for _, success, code in rows if not success]
        results[command] = {"attempts": len(rows), "errors": len(errors), "first_error": next(iter(errors), None)}
        if times:
            results[command].update(p50=times[math.ceil(0.50 * len(times)) - 1],
                                    p95=times[math.ceil(0.95 * len(times)) - 1], worst=times[-1])
    return results


def measure(args, emit):
    bridge_args = (args.binary, args.root, args.storage, args.output, "main", args.cpus)

    def rpc(bridge, label, command, full=False, **params):
        wall, reply = bridge.call(command, **params)
        emit(label, compact(wall, reply, full))
        return reply

    def grep(bridge, label, word, full=False, **params):
        return rpc(bridge, label, "grep", full, pattern=word, max_results=3, **params)

    def search(bridge, label, word, full=False):
        return rpc(bridge, label, "semantic_search", full, query=word, top_k=3)

    manifest = json.loads(args.manifest.read_text())
    emit("manifest", manifest)
    if not args.meaning:
        with Bridge(args.binary, args.root, args.storage.with_name(args.storage.name + "-search"),
                    args.output, "first-search", args.cpus) as bridge:
            emit("cold_search_open", compact(*bridge.configure(), True))
            search(bridge, "first_search", RARE, True)
            emit("first_search_resources", bridge.resources())

    with Bridge(*bridge_args) as bridge:
        emit("open", compact(*bridge.configure(meaning=args.meaning), True))
        emit("open_resources", bridge.resources())
        grep(bridge, "first_grep", RARE, True)
        search(bridge, "search_after_grep", RARE, True)
        emit("first_requests_resources", bridge.resources())

        values = defaultdict(list)
        stop = threading.Event()
        threads = probes(bridge, stop, values)
        try:
            start = now()
            until = start + args.wait
            while now() < until:
                try:
                    ready = bridge.fill.get(timeout=max(0, min(until - now(), 30)))
                    emit("idle_ready", ready)
                    break
                except queue.Empty:
                    emit("idle_progress", {"probe_summary": probe_summary(values), **bridge.resources()})
            else:
                emit("idle_timeout", {"wait_seconds": args.wait})
        finally:
            stop.set()
            for thread in threads:
                thread.join()
        emit("idle_probes", probe_summary(values))
        emit("idle_resources", bridge.resources())
        rpc(bridge, "status_after_idle", "status")
        emit("disk_after_idle", disk(args.storage))

        if args.meaning:
            until = now() + args.meaning_wait
            while True:
                reply = search(bridge, "meaning", "Which coastal habitat shelters fish in the cove?", True)
                emit("meaning_resources", bridge.resources())
                progress = reply.get("document_meaning", {})
                if now() >= until or progress.get("cause") in ("engine_missing", "model_missing"):
                    break
                time.sleep(min(30, max(0, until - now())))
            emit("meaning_disk", disk(args.storage))
            return

        for i in range(args.repeats):
            grep(bridge, f"warm_{i}_grep_rare", RARE, i == 0)
            grep(bridge, f"warm_{i}_grep_frequent", FREQUENT, i == 0)
            grep(bridge, f"warm_{i}_grep_no_literal", r"\p{Greek}{3,}", i == 0)
            search(bridge, f"warm_{i}_search_rare", RARE, i == 0)
            search(bridge, f"warm_{i}_search_frequent", FREQUENT, i == 0)
            rpc(bridge, f"warm_{i}_search_no_literal", "semantic_search", i == 0, pattern=r"\p{Greek}{3,}", top_k=3)
        emit("warm_resources", bridge.resources())

        for key, file in manifest["sentinels"].items():
            reply = rpc(bridge, f"sample_{key}", "read", False, file=file)
            emit(f"sample_{key}_coverage", {"has_marker": FREQUENT in (reply.get("text") or "")})

        if args.changes:
            def wait_for_change(label, word, desired, **params):
                started = now()
                for i in count():
                    reply = grep(bridge, f"{label}_{i}", word, i == 0, **params)
                    elapsed = now() - started
                    if reply.get("total_matches") == desired or elapsed >= args.wait:
                        emit(label, {"observed": reply.get("total_matches"), "expected": desired,
                                     "elapsed_ms": milliseconds(elapsed), "requests": i + 1})
                        break
                    time.sleep(1)

            file = args.root / manifest["sentinels"]["eml"]
            file.write_bytes(email(3_000_000, extra=CHANGE))
            wait_for_change("edit_one", CHANGE, 1)
            added = args.root / "added"
            added.mkdir()
            for i in range(1000):
                (added / f"added-{i:04d}.eml").write_bytes(email(4_000_000 + i, extra=ADDED))
            wait_for_change("add_1000", ADDED, 1000)
            rename = args.root / "mail" / "rename-me"
            if rename.exists():
                renamed = rename.with_name("renamed")
                rename.rename(renamed)
                wait_for_change("rename_10000_new", "Record 0020000", 1, path="mail/renamed")
                wait_for_change("rename_10000_old", "Record 0020000", 0, path="mail/rename-me")
            emit("change_resources", bridge.resources())

        # Reconfigure away and back without stopping this stdio process.
        empty = args.output / "empty"
        empty.mkdir()
        emit("switch_away", compact(*bridge.configure(empty), True))
        emit("reopen", compact(*bridge.configure(), True))
        grep(bridge, "reopen_grep", RARE, True)
        emit("reopen_resources", bridge.resources())

    with Bridge(*bridge_args[:4], "restart", bridge_args[5]) as bridge:
        emit("restart_open", compact(*bridge.configure(), True))
        grep(bridge, "restart_grep", RARE, True)
        emit("restart_resources", bridge.resources())
    emit("disk_after_restart", disk(args.storage))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "root", "manifest", "storage", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--cpus", type=int, default=8)
    parser.add_argument("--wait", type=float, default=240, help="maximum seconds to wait for an idle round or a change")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--changes", action="store_true", help="modify files in a disposable library")
    parser.add_argument("--meaning", action="store_true", help="enable the provisioned local document model")
    parser.add_argument("--meaning-wait", type=float, default=0, help="how long to observe meaning fill after text fill")
    args = parser.parse_args()
    for name in ("binary", "root", "manifest", "storage", "output"):
        setattr(args, name, getattr(args, name).resolve())
    get_affinity = getattr(os, "sched_getaffinity")
    set_affinity = getattr(os, "sched_setaffinity")
    cpus = sorted(get_affinity(0))
    if not 0 < args.cpus <= len(cpus):
        parser.error(f"--cpus must be between 1 and {len(cpus)}")
    set_affinity(0, cpus[:args.cpus])
    args.storage.mkdir()
    args.output.mkdir()

    with (args.output / "results.jsonl").open("w", encoding="utf-8") as results:
        start = now()

        def emit(phase, data):
            line = json.dumps({"phase": phase, "elapsed_ms": milliseconds(now() - start), **data})
            results.write(line + "\n")
            results.flush()
            print(line, flush=True)

        measure(args, emit)


if __name__ == "__main__":
    main()
