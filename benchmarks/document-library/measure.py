#!/usr/bin/env python3
"""Measure the production AFT stdio RPCs over a generated Linux library."""

import argparse
from collections import defaultdict
from contextlib import contextmanager, nullcontext
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import count
import json
import math
import os
from pathlib import Path
import queue
import re
import struct
import subprocess
import threading
import time

from build import ADDED, CHANGE, FREQUENT, RARE, email


CLOCK = os.sysconf("SC_CLK_TCK")
FIELDS = ("success", "code", "message", "search_ms", "files_searched", "files_examined", "entries_examined",
          "files_read_directly", "index_status", "total_matches", "total_results", "result_count",
          "documents_pending", "documents_unreadable", "documents_over_limit", "document_walk_incomplete",
          "documents_partly_searched", "document_errors", "document_meaning", "complete", "search_index")
READY = re.compile(r"the text of documents is ready.*candidates=(\d+).*cloud_only=(\d+).*over_limit=(\d+).*ms=(\d+)")


@contextmanager
def vector_fixture():
    counts = {"requests": 0, "items": 0, "dims": 384}
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            if self.path != "/api/embed":
                self.send_error(404)
                return
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            texts = data["input"]
            if isinstance(texts, str):
                texts = [texts]
            vectors = []
            for text in texts:
                digest = hashlib.blake2b(text.encode(), digest_size=48).digest()
                vectors.append([0.05103104 if byte & (1 << bit) else -0.05103104
                                for byte in digest for bit in range(8)])
            with lock:
                counts["requests"] += 1
                counts["items"] += len(vectors)
            payload = json.dumps({"embeddings": vectors}, separators=(",", ":")).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", counts
        finally:
            server.shutdown()
            thread.join()


def now():
    return time.monotonic()


def milliseconds(seconds):
    return round(seconds * 1000, 2)


def proc_stats(pid):
    base = Path("/proc", str(pid))
    try:
        raw = (base / "stat").read_text()
        stat = raw.rsplit(")", 1)[1].split()
        image = raw[raw.index("(") + 1:raw.rindex(")")]
        status = (base / "status").read_text()
        peak = re.search(r"^VmHWM:\s+(\d+)", status, re.M)
        rss = re.search(r"^VmRSS:\s+(\d+)", status, re.M)
        try:
            command = (base / "cmdline").read_bytes().split(b"\0")
        except PermissionError:
            command = []
        return int(stat[11]) + int(stat[12]), int(peak[1]) if peak else 0, int(rss[1]) if rss else 0, command, image
    except (OSError, IndexError, ValueError):
        return None


def children(pid):
    tasks = Path("/proc", str(pid), "task")
    try:
        threads = list(tasks.iterdir())
    except OSError:
        return set()
    result = set()
    has_children_file = False
    for thread in threads:
        try:
            result.update(map(int, (thread / "children").read_text().split()))
            has_children_file = True
        except OSError:
            pass
    if not has_children_file:
        for task in Path("/proc").iterdir():
            if not task.name.isdecimal():
                continue
            try:
                ppid = int((task / "stat").read_text().rsplit(")", 1)[1].split()[1])
            except (OSError, ValueError, IndexError):
                continue
            if ppid == pid:
                result.add(int(task.name))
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
                "RUST_LOG": "warn,aft::data_layer=info", "NO_COLOR": "1",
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
            if (m := READY.search(line)) and int(m[1]) != 0:
                self.fill.put({"since_spawn_ms": milliseconds(now() - self.started),
                               **dict(zip(("candidates", "cloud_only", "over_limit", "round_ms"), map(int, m.groups())))})

    def sample(self):
        pid = self.proc.pid
        while not self.ended.is_set():
            image = None
            if row := proc_stats(pid):
                self.aft = (row[0], row[1], max(self.aft[2], row[2]))
                image = row[4]
            total_rss = 0
            for child in children(pid):
                row = proc_stats(child)
                if row and (b"--aft-document-reader" in row[3] or (not row[3] and row[4] == image)):
                    self.readers[child] = row[:2]
                    total_rss += row[2]
            self.reader_rss = max(self.reader_rss, total_rss)
            self.ended.wait(0.1)

    def resources(self):
        readers = list(self.readers.values())
        current = proc_stats(self.proc.pid)
        return {"aft_cpu_ms": milliseconds(self.aft[0] / CLOCK), "aft_peak_rss_kib": self.aft[1],
                "aft_rss_kib": current[2] if current else None,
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

    def configure(self, root=None, meaning=False, vector_url=None, **params):
        semantic = {"documents": "on_device" if meaning else "off"}
        if vector_url is not None:
            semantic = {"documents": "provider", "backend": "ollama", "model": "fixture-384",
                        "base_url": vector_url, "max_batch_size": 8}
        return self.call("configure", **params, project_root=str(root or self.root), harness="opencode", config=[{
            "tier": "user", "doc": json.dumps({"indexes": {"trigram": True, "semantic": meaning and not vector_url,
                                                            "callgraph": False}, "semantic": semantic,
                                                "documents": {"scans": False}}),
        }])

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.exit_resources = self.resources()
        self.stdin.close()
        try:
            self.proc.wait(timeout=30)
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


def memberships(storage):
    lists = []
    for path in storage.glob("**/documents/lists/*"):
        if not path.is_file() or path.name.startswith("."):
            continue
        try:
            with path.open("rb") as handle:
                header = handle.readline()
                if header == b"AFT Document List 3\n":
                    root = json.loads(handle.readline())
                    handle.read(16)
                    entries = json.load(handle)["entries"]
                elif header == b"AFT Document List 4\n":
                    size, = struct.unpack("<I", handle.read(4))
                    root = handle.read(size).decode()
                    handle.read(16)
                    count, path_bytes = struct.unpack("<II", handle.read(8))
                    # The first eight bytes of each 660-byte record locate its path.
                    records = handle.read(count * 660)
                    paths = handle.read(path_bytes)
                    entries = [paths[at:at + size].decode()
                               for at, size in (struct.unpack_from("<II", records, 660 * i)
                                                for i in range(count))]
                else:
                    continue
        except (OSError, ValueError, KeyError, struct.error):
            continue
        names = sorted(entries)
        digest = hashlib.sha256()
        counts = defaultdict(int)
        for name in names:
            digest.update(name.encode() + b"\0")
            counts[Path(name).suffix] += 1
        lists.append({"root": root, "entries": len(names), "formats": counts,
                      "path_set_sha256": digest.hexdigest(), "first": names[:3], "last": names[-3:]})
    return lists


def vectors(storage):
    stats = []
    for path in storage.glob("**/document-vectors-v1/roots/*.json"):
        try:
            member = json.loads(path.read_text())
            files = member["files"]
            stats.append({"root": member["root"], "members": len(files),
                          "passages": sum(len(file["passages"]) for file in files.values())})
        except (OSError, KeyError, ValueError):
            continue
    return stats


def cache_entries(storage):
    return {file.name: file.stat().st_ino for folder in storage.glob("**/documents/[0-9a-f][0-9a-f]")
            for file in folder.iterdir() if re.fullmatch(r"[0-9a-f]{32}-.+-\d+", file.name)}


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


def probes(bridge, stop, results, neighbor=None):
    commands = [("read", {"file": "probe.rs"}),
                ("grep", {"pattern": "libraryprobe", "include": "*.rs", "max_results": 3}),
                ("bash", {"params": {"command": "printf benchmark", "timeout": 3000}})]
    if neighbor:
        commands.append(("read", {"file": str(neighbor / "neighbor.rs"), "session_id": "neighbor"}))

    def run(command, params):
        label = "neighbor_read" if params.get("session_id") == "neighbor" else command
        while not stop.is_set():
            started = now()
            try:
                wall, reply = bridge.call(command, **params)
                results[label].append((wall, reply.get("success") is True, reply.get("code")))
            except (OSError, RuntimeError) as err:
                results[label].append((milliseconds(now() - started), False, str(err)))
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


def measure(args, emit, fixture=None):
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
    emit("benchmark_config", {"cpus": args.cpus, "document_limit_override": os.getenv("AFT_BENCH_DOCUMENT_LIMIT"),
                              "meaning": args.meaning, "fake_vectors": fixture is not None})
    if not args.meaning and not args.pressure:
        with Bridge(args.binary, args.root, args.storage.with_name(args.storage.name + "-search"),
                    args.output, "first-search", args.cpus) as bridge:
            emit("cold_search_open", compact(*bridge.configure(), True))
            search(bridge, "first_search", RARE, True)
            emit("first_search_resources", bridge.resources())

        with Bridge(args.binary, args.root, args.storage.with_name(args.storage.name + "-grep"),
                    args.output, "first-grep", args.cpus) as bridge:
            emit("cold_grep_open", compact(*bridge.configure(), True))
            grep(bridge, "first_grep", RARE, True)
            emit("first_grep_resources", bridge.resources())

    with Bridge(*bridge_args) as bridge:
        neighbor = None
        if args.neighbor:
            neighbor = args.output / "small-project"
            neighbor.mkdir()
            (neighbor / "neighbor.rs").write_text("fn small_project() {}\n", encoding="utf-8")
            emit("neighbor_open", compact(*bridge.configure(neighbor, session_id="neighbor"), True))
        emit("open", compact(*bridge.configure(meaning=args.meaning, vector_url=fixture[0] if fixture else None), True))
        emit("open_resources", bridge.resources())

        values = defaultdict(list)
        stop = threading.Event()
        threads = probes(bridge, stop, values, neighbor)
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
        if args.settle_seconds:
            time.sleep(args.settle_seconds)
            emit("settled_resources", {"wait_seconds": args.settle_seconds, **bridge.resources()})
        rpc(bridge, "status_after_idle", "status")
        emit("disk_after_idle", disk(args.storage))
        emit("idle_document_lists", {"lists": memberships(args.storage)})

        if args.meaning:
            until = now() + args.meaning_wait
            while True:
                reply = search(bridge, "meaning", "Which coastal habitat shelters fish in the cove?", True)
                emit("meaning_resources", bridge.resources())
                progress = reply.get("document_meaning", {}) or {}
                if fixture:
                    emit("meaning_fixture", dict(fixture[1]))
                complete = progress.get("total", 0) > 0 and progress.get("ready") == progress.get("total")
                if now() >= until or complete or progress.get("cause") in ("engine_not_installed", "no_document_model"):
                    break
                time.sleep(min(30, max(0, until - now())))
            emit("meaning_disk", disk(args.storage))
            emit("meaning_membership", {"roots": vectors(args.storage)})
            return

        if args.pressure:
            before = cache_entries(args.storage)
            emit("pressure_idle_keys", {"keys": len(before)})
            for i in range(args.repeats):
                grep(bridge, f"pressure_grep_{i}", "librarypressureword", i == 0)
                after = cache_entries(args.storage)
                emit("pressure_turnover", {"round": i, "keys": len(after),
                                           "evicted": len(before.keys() - after.keys()),
                                           "added": len(after.keys() - before.keys()),
                                           "rewritten": sum(before[key] != after[key] for key in before.keys() & after.keys()),
                                           **bridge.resources()})
                before = after
            emit("pressure_disk", disk(args.storage))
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
            reply = rpc(bridge, f"sample_{key}", "read", False, file=str(args.root / file))
            emit(f"sample_{key}_coverage", {"has_marker": FREQUENT in (reply.get("content") or "")})

        if args.changes:
            def wait_for_change(label, word, desired, **params):
                started = now()
                for i in count():
                    reply = grep(bridge, f"{label}_{i}", word, i == 0, **params)
                    elapsed = now() - started
                    observed = reply.get("total_matches")
                    if desired == 0 and reply.get("code") == "path_not_found":
                        observed = 0
                    if observed == desired or elapsed >= args.wait:
                        emit(label, {"observed": observed, "expected": desired,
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
    emit("restart_document_lists", {"lists": memberships(args.storage)})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "root", "manifest", "storage", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--cpus", type=int, default=8)
    parser.add_argument("--wait", type=float, default=240, help="maximum seconds to wait for an idle round or a change")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--changes", action="store_true", help="modify files in a disposable library")
    parser.add_argument("--neighbor", action="store_true", help="probe a small project bound to a separate session")
    parser.add_argument("--settle-seconds", type=float, default=0, help="sample current AFT RSS after idle fill settles")
    parser.add_argument("--meaning", action="store_true", help="enable the provisioned local document model")
    parser.add_argument("--fake-vectors", action="store_true", help="measure a loopback stand-in with normalized 384-D rows")
    parser.add_argument("--pressure", action="store_true", help="record cache turnover after each broad pressure query")
    parser.add_argument("--meaning-wait", type=float, default=0, help="how long to observe meaning fill after text fill")
    args = parser.parse_args()
    args.meaning |= args.fake_vectors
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

        with vector_fixture() if args.fake_vectors else nullcontext() as fixture:
            measure(args, emit, fixture)


if __name__ == "__main__":
    main()
