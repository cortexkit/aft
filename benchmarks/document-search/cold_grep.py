#!/usr/bin/env python3
"""Measure the first grep of generated documents in Agent Foundational Toolkit."""

import argparse
import json
import os
from pathlib import Path
import platform
import queue
import statistics
import subprocess
import tempfile
import threading
import time
import zipfile


NEEDLE = "benchneedle"
CASES = {"email": 10_000, "mailbox": 10_000, "office": 2_000}


def body(index):
    marker = NEEDLE if index % 100 == 0 else "routine"
    return f"Synthetic dispatch {index:05} {marker}. A field check found the panels in good order."


def email(index):
    return (
        "From: Field Office <mail@example.invalid>\n"
        "To: Dispatch <dispatch@example.invalid>\n"
        f"Subject: Field report {index:05}\n"
        "Date: Mon, 02 Feb 2026 12:00:00 +0000\n"
        "MIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\n\n"
        f"{body(index)}\n"
    ).encode()


def word(path, index):
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("_rels/.rels", """<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="main" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>""")
        archive.writestr("[Content_Types].xml", """<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>""")
        archive.writestr("word/document.xml", f"""<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{body(index)}</w:t></w:r></w:p></w:body></w:document>""")


def pdf(path, index):
    stream = f"BT /F1 12 Tf 36 700 Td ({body(index)}) Tj ET\n".encode()
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        f"<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"endstream",
    ]
    data = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for number, item in enumerate(objects, 1):
        offsets.append(len(data))
        data.extend(f"{number} 0 obj\n".encode() + item + b"\nendobj\n")
    xref = len(data)
    data.extend(b"xref\n0 6\n0000000000 65535 f \n")
    for offset in offsets:
        data.extend(f"{offset:010} 00000 n \n".encode())
    data.extend(f"trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
    path.write_bytes(data)


def generate(root, case, count):
    root.mkdir()
    if case == "mailbox":
        with (root / "archive.mbox").open("wb") as archive:
            for index in range(count):
                archive.write(b"From mail@example.invalid Mon Feb  2 12:00:00 2026\n")
                archive.write(email(index) + b"\n")
    else:
        for index in range(count):
            name = root / f"record-{index:05}"
            if case == "email":
                name.with_suffix(".eml").write_bytes(email(index))
            elif (index // 100 + index) % 2 == 0:
                word(name.with_suffix(".docx"), index)
            else:
                pdf(name.with_suffix(".pdf"), index)


def call(proc, replies, command, *, allow_timeout=False, reply_seconds=120, **params):
    assert proc.stdin is not None
    proc.stdin.write(json.dumps({"id": command, "command": command, **params}) + "\n")
    proc.stdin.flush()
    deadline = time.monotonic() + reply_seconds
    while True:
        line = replies.get(timeout=max(0, deadline - time.monotonic()))
        if line is None:
            raise RuntimeError(f"AFT exited during {command}")
        reply = json.loads(line)
        if reply.get("id") == command:
            if not reply.get("success") and not (allow_timeout and reply.get("code") == "read_deadline_exceeded"):
                raise RuntimeError(reply)
            return reply


def pin(cpus):
    if platform.system() == "Linux":
        get_affinity = getattr(os, "sched_getaffinity")
        set_affinity = getattr(os, "sched_setaffinity")
        available = sorted(get_affinity(0))
        if len(available) < cpus:
            raise ValueError(f"requested {cpus} CPUs, only {len(available)} available")
        set_affinity(0, available[:cpus])
    elif os.name == "nt":
        import ctypes as c
        from ctypes.wintypes import HANDLE

        kernel = c.windll.kernel32
        kernel.GetCurrentProcess.restype = HANDLE
        kernel.GetProcessAffinityMask.argtypes = [HANDLE, c.POINTER(c.c_size_t), c.POINTER(c.c_size_t)]
        kernel.SetProcessAffinityMask.argtypes = [HANDLE, c.c_size_t]
        process = kernel.GetCurrentProcess()
        current, system = c.c_size_t(), c.c_size_t()
        if not kernel.GetProcessAffinityMask(process, c.byref(current), c.byref(system)):
            raise c.WinError()
        available = [bit for bit in range(current.value.bit_length()) if current.value & (1 << bit)]
        if len(available) < cpus:
            raise ValueError(f"requested {cpus} CPUs, only {len(available)} available")
        if not kernel.SetProcessAffinityMask(process, sum(1 << bit for bit in available[:cpus])):
            raise c.WinError()


def run(binary, project, storage, cpus, allow_incomplete, reply_seconds):
    storage.mkdir()
    # The generated folders aren't Git checkouts even when our scratch directory
    # is under a checkout. An ordinary Git-wide grep omits Word and PDF files.
    env = {**os.environ, "AFT_STORAGE_DIR": str(storage), "RAYON_NUM_THREADS": str(cpus), "RUST_LOG": "warn",
           "GIT_CEILING_DIRECTORIES": str(project.parent)}

    with (storage / "stderr.txt").open("w+", encoding="utf-8") as errors, subprocess.Popen(
        [str(binary)], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=errors, text=True, encoding="utf-8", cwd=project,
    ) as proc:
        replies = queue.Queue()
        pipe = proc.stdout
        assert pipe is not None and proc.stdin is not None

        def drain():
            for line in pipe:
                replies.put(line)
            replies.put(None)

        threading.Thread(target=drain, daemon=True).start()
        try:
            call(proc, replies, "configure", project_root=str(project), harness="opencode", config=[{
                "tier": "user",
                "doc": json.dumps({"indexes": {"trigram": False, "semantic": False, "callgraph": False}}),
            }])
            started = time.monotonic()
            reply = call(proc, replies, "grep", allow_timeout=allow_incomplete, reply_seconds=reply_seconds,
                         pattern=NEEDLE, max_results=3)
            wall = time.monotonic() - started
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            errors.seek(0)
            stderr = errors.read()
            if stderr:
                print(stderr.rstrip(), flush=True)
    fields = ("code", "search_ms", "files_searched", "total_matches", "documents_pending", "documents_unreadable",
              "document_walk_incomplete", "documents_partly_searched", "complete")
    result = {key: reply[key] for key in fields if key in reply}
    return {"wall_ms": round(1000 * wall, 2), **result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, default=Path("target/scratch"))
    parser.add_argument("--case", action="append", choices=CASES)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--cpus", type=int, default=8)
    parser.add_argument("--reply-seconds", type=int, default=120, help="how long the harness waits for a grep reply")
    parser.add_argument("--smoke", action="store_true", help="exercise the harness with four items per case")
    parser.add_argument("--allow-incomplete", action="store_true", help="record times when the grep deadline leaves work pending")
    args = parser.parse_args()
    if min(args.runs, args.cpus, args.reply_seconds) < 1:
        parser.error("--runs, --cpus and --reply-seconds must be positive")
    pin(args.cpus)
    args.work_dir.mkdir(exist_ok=True, parents=True)
    print(json.dumps({"platform": platform.platform(), "host_cpus": os.cpu_count(), "requested_cpus": args.cpus}), flush=True)
    with tempfile.TemporaryDirectory(dir=args.work_dir.resolve(), prefix="cold-grep-") as temporary:
        root = Path(temporary)
        for case in args.case or CASES:
            count = 4 if args.smoke else CASES[case]
            project = root / case
            generate(project, case, count)
            results = []
            for i in range(args.runs):
                row = run(args.binary.resolve(strict=True), project, root / f"{case}-cache-{i}", args.cpus,
                          args.allow_incomplete, args.reply_seconds)
                print(json.dumps({"case": case, "run": i + 1, **row}), flush=True)
                if (row.get("files_searched") != (1 if case == "mailbox" else count)
                        or row.get("total_matches") != (count + 99) // 100
                        or row.get("complete") is False):
                    incomplete = row.get("documents_pending", 0) > 0 or row.get("code") == "read_deadline_exceeded"
                    if not (args.allow_incomplete and incomplete):
                        raise RuntimeError(f"{case} grep did not search the full generated corpus")
                results.append(row["wall_ms"])
            print(json.dumps({"case": case, "median_wall_ms": statistics.median(results)}), flush=True)


if __name__ == "__main__":
    main()
