#!/usr/bin/env python3
"""Measure photo text in a fresh AFT cache with no private input.

Benchmark-only dependencies: Pillow 12.2.0 and psutil 7.2.2. Use an AFT binary
built for this machine. AFT installs its pinned runtime and OCR models itself.
"""

import argparse
import json
import os
import random
import subprocess
import threading
import time
from collections import defaultdict
from pathlib import Path

import psutil
from PIL import Image, ImageDraw, ImageFont


SAMPLES = {
    "en": (
        ["Dear Morgan", "Your blue lantern was delivered", "Please keep the painted receipt", "The workshop opens on Monday"],
        ["Orchard workshop receipt", "Four alder baskets", "Total 7316 coins", "Paid by card"],
        ["Noticeboard", "The alder lantern is ready", "Order reference 7352"],
    ),
    "de": (
        ["Liebe Frau Jäger", "Die grüne Lampe wurde geliefert", "Bitte bewahren Sie den Beleg auf", "Die Mühle öffnet am Montag"],
        ["Quittung der Mühle", "Fünf grüne Körbe", "Betrag 7316 Euro", "Mit Karte bezahlt"],
        ["Werkstatt", "Die grüne Lampe ist fertig", "Auftrag 7352"],
    ),
    "tr": (
        ["Sayın Deniz Yılmaz", "Yeşil feneriniz teslim edildi", "Lütfen ödeme belgenizi saklayın", "Atölye pazartesi günü açılır"],
        ["Küçük göl makbuzu", "Üç yeşil sepet", "Toplam 7316 lira", "Kart ile ödendi"],
        ["Bildirimler", "Yeşil fener siparişiniz hazır", "Sipariş numarası 7352"],
    ),
}
KINDS = ("letter", "receipt", "screenshot", "no text")
BATCH = 20


def generate(folder, count, font_path):
    folder.mkdir()
    face = ImageFont.truetype(str(font_path), 37)
    truth = {}
    for i in range(count):
        kind = i % len(KINDS)
        lang = tuple(SAMPLES)[(i // len(KINDS)) % len(SAMPLES)]
        name = f"photo-{i // BATCH:03}-{i:04}.png"
        rgb = (251, 249, 242) if kind != 2 else (226, 238, 246)
        image = Image.new("RGB", (900, 600), rgb)
        draw = ImageDraw.Draw(image)
        rand = random.Random(i)
        if kind == 3:
            for _ in range(28):
                x, y = rand.randrange(830), rand.randrange(530)
                draw.ellipse((x, y, x + rand.randrange(15, 70), y + rand.randrange(15, 70)),
                             fill=tuple(rand.randrange(65, 228) for _ in range(3)))
            lines = []
        else:
            lines = [*SAMPLES[lang][kind], str(20000 + i)]
            for y, line in enumerate(lines, start=1):
                draw.text((64, y * 74), line, font=face, fill=(23, 24, 28))
        # A fine, visually gray paper grain keeps every fixture over 30 KiB.
        grain = bytes(rand.randint(206, 232) for _ in range(900 * 32 * 3))
        image.paste(Image.frombytes("RGB", (900, 32), grain), (0, 568))
        path = folder / name
        image.save(path)
        assert path.stat().st_size >= 30 * 1024, path
        truth[name] = (lang, KINDS[kind], " ".join(lines).split())
    return truth


class ProcessSample:
    def __init__(self, pid):
        self.root = psutil.Process(pid)
        self.clock = {}
        self.peak_rss = 0
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.sample, daemon=True)

    def sample(self):
        while True:
            rss = 0
            for process in [self.root, *self.root.children(recursive=True)]:
                try:
                    with process.oneshot():
                        cpu = process.cpu_times()
                        key = (process.pid, process.create_time())
                        self.clock[key] = (self.clock.get(key, (0.0, 0.0))[0], cpu.user + cpu.system)
                        rss += process.memory_info().rss
                except (psutil.NoSuchProcess, psutil.AccessDenied):
                    pass
            self.peak_rss = max(self.peak_rss, rss)
            if self.stop.wait(0.05):
                break

    def __enter__(self):
        cpu = self.root.cpu_times()
        taken = cpu.user + cpu.system
        self.clock[(self.root.pid, self.root.create_time())] = (taken, taken)
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.thread.join()

    def processor_seconds(self):
        return sum(last - first for first, last in self.clock.values())


class Aft:
    def __init__(self, executable, folder, workspace, log):
        cache = workspace / "cache"
        storage = workspace / "storage"
        home = workspace / "home"
        for directory in (cache, storage, home):
            directory.mkdir(exist_ok=True)
        env = dict(os.environ, HOME=str(home), USERPROFILE=str(home), AFT_CACHE_DIR=str(cache),
                   AFT_STORAGE_DIR=str(storage), XDG_CONFIG_HOME=str(home / "config"),
                   XDG_DATA_HOME=str(home / "data"), XDG_CACHE_HOME=str(home / "cache"),
                   GIT_CEILING_DIRECTORIES=str(workspace),
                   AFT_TEST_DISABLE_LSP_AUTO_INSTALL="1")
        for key in ("ORT_DYLIB_PATH", "GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY"):
            env.pop(key, None)
        self.child = subprocess.Popen([str(executable)], cwd=folder, env=env, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=log, encoding="utf-8")
        self.count = 0
        settings = {"indexes": {"trigram": False, "semantic": False, "callgraph": False},
                    "documents": {"scans": True}}
        self.call("configure", harness="opencode", project_root=str(folder),
                  config=[{"tier": "user", "source": str(home / "aft.jsonc"), "doc": json.dumps(settings)}])

    def call(self, command, **arguments):
        self.count += 1
        request = dict(id=f"pictures-{self.count}", command=command, **arguments)
        self.child.stdin.write(json.dumps(request) + "\n")
        self.child.stdin.flush()
        for line in self.child.stdout:
            result = json.loads(line)
            if result.get("id") == request["id"]:
                if not result.get("success"):
                    raise RuntimeError(result)
                return result
        raise RuntimeError(f"AFT stopped waiting for {request}")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.child.stdin.close()
        try:
            self.child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()


def test_grep(aft):
    start = time.monotonic()
    reply = aft.call("grep", pattern="7316")
    return dict(seconds=time.monotonic() - start, matches=reply.get("total_matches"),
                pending=reply.get("documents_pending", 0), complete=reply.get("complete"))


def alignment(expected, seen):
    # Minimize word errors, then maximize exact matches among ties.
    rates = [(j, 0, 0, 0, j) for j in range(len(seen) + 1)]
    for i, wanted in enumerate(expected, start=1):
        row = [(i, 0, 0, i, 0)]
        for j, got in enumerate(seen, start=1):
            cost, right, sub, delete, insert = rates[j - 1]
            diagonal = (cost, right - 1, sub, delete, insert) if wanted == got else (
                cost + 1, right, sub + 1, delete, insert)
            cost, right, sub, delete, insert = rates[j]
            omit = (cost + 1, right, sub, delete + 1, insert)
            cost, right, sub, delete, insert = row[-1]
            add = (cost + 1, right, sub, delete, insert + 1)
            row.append(min(diagonal, omit, add))
        rates = row
    cost, right, sub, delete, insert = rates[-1]
    return {"word_edits": cost, "words_right": -right, "substitutions": sub,
            "deletions": delete, "insertions": insert}


def recognize(aft, truth):
    quality = defaultdict(lambda: defaultdict(int))
    rows = {}
    with ProcessSample(aft.child.pid) as sample:
        started = time.monotonic()
        for batch in range((len(truth) + BATCH - 1) // BATCH):
            prefix = f"photo-{batch:03}-"
            timeout = time.monotonic() + 150
            while True:
                reply = aft.call("grep", pattern=r"\S.*", include=f"{prefix}*.png", max_results=500)
                if reply.get("documents_pending", 0) == 0:
                    break
                if time.monotonic() >= timeout:
                    raise RuntimeError(f"batch {batch} remained unread: {reply.get('text')}")
                if batch == 0:
                    time.sleep(2)
            if reply.get("documents_unreadable", 0):
                raise RuntimeError(reply.get("text"))
            recognized = defaultdict(list)
            for match in reply.get("matches", []):
                if match.get("place") == "photo":
                    recognized[Path(match["file"]).name].append((match["line"], match["line_text"]))
            for name, (lang, kind, expected) in truth.items():
                if not name.startswith(prefix):
                    continue
                seen = " ".join(text for _, text in sorted(recognized[name])).split()
                group = quality[f"{kind}/{lang}"]
                group["pictures"] += 1
                group["words_expected"] += len(expected)
                for metric, value in alignment(expected, seen).items():
                    group[metric] += value
                rows[name] = {"lang": lang, "kind": kind, "expected": expected, "seen": seen}
            if batch % 2 == 0:
                print(f"OCR: {min((batch + 1) * BATCH, len(truth))}/{len(truth)} pictures", flush=True)
        elapsed = time.monotonic() - started
    return dict(seconds=elapsed, seconds_per_picture=elapsed / len(truth),
                cpu_seconds=sample.processor_seconds(), cpu_seconds_per_picture=sample.processor_seconds() / len(truth),
                sampled_peak_rss_bytes=sample.peak_rss, quality=dict(quality)), rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aft", type=Path, required=True)
    parser.add_argument("--workspace", type=Path, required=True, help="fresh or nonexistent directory")
    parser.add_argument("--font", type=Path, required=True)
    parser.add_argument("--count", type=int, default=2000)
    args = parser.parse_args()
    args.workspace = args.workspace.resolve()
    args.aft = args.aft.resolve()
    args.workspace.mkdir(parents=True, exist_ok=True)
    folder = args.workspace / "pictures"
    truth = generate(folder, args.count, args.font)
    print(f"Made {len(truth)} invented pictures", flush=True)
    with (args.workspace / "aft.log").open("w", encoding="utf-8") as log:
        with Aft(args.aft, folder, args.workspace, log) as aft:
            before = [test_grep(aft), test_grep(aft)]
            print(f"Grep before recognition: {before}", flush=True)
            if any(row["pending"] != len(truth) or row["matches"] != 0 for row in before):
                raise RuntimeError("cold grep did not see a plain folder of unknown pictures")
            report, rows = recognize(aft, truth)
        with Aft(args.aft, folder, args.workspace, log) as aft:
            after = [test_grep(aft), test_grep(aft)]
    if any(row["pending"] or not row["matches"] for row in after):
        raise RuntimeError(f"warm grep did not find the saved OCR: {after}")
    cache = args.workspace / "cache"
    cache_bytes = sum(path.stat().st_size for path in cache.rglob("*") if path.is_file() and
                      ("documents" in path.parts or "document-lists" in path.parts))
    report.update(pictures=len(truth), grep_before=before, grep_after=after,
                  cache_bytes=cache_bytes, cache_bytes_per_picture=cache_bytes / len(truth),
                  platform=os.name, font=args.font.name)
    (args.workspace / "words.json").write_text(json.dumps(rows, ensure_ascii=False), encoding="utf-8")
    (args.workspace / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    print(json.dumps(report, indent=2), flush=True)


if __name__ == "__main__":
    main()
