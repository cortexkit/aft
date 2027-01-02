#!/usr/bin/env python3
"""Run tool calls against an exact AFT program, with no plugin or service installation."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import time

from shipped_aft import Broker, BrokerError, Refused, isolated_env, require


NEEDLE = "shipped_aft_unique_fixture"


def fixture(work, *, semantic=False):
    project = work / "project"
    project.mkdir()
    config = project / ".cortexkit"
    config.mkdir()
    (config / "aft.jsonc").write_text(json.dumps({
        "indexes": {"semantic": semantic}, "lsp": {"diagnostics_on_edit": False},
        "sandbox": {"profile": {"head": "off"}}, "format_on_edit": False,
    }), encoding="utf-8")
    return project


def text(reply):
    return "\n".join(part["text"] for part in reply["content"])


def text_parts(reply):
    return "\n".join(part["text"] for part in reply["content"] if part["type"] == "text")


def shipped(binary, work, env, read_only):
    project = fixture(work)
    source = project / "fixture.py"
    original = f"def {NEEDLE}():\n    return 'original'\n".encode()
    source.write_bytes(original)
    with Broker(binary, work, env) as aft:
        route = aft.bind(project, "shipped-aft")
        reply = aft.tool(route, "read", {"path": source.name})
        require(NEEDLE in text(reply) and "return 'original'" in text(reply), f"wrong read result: {reply!r}")
        if not read_only:
            aft.tool(route, "edit", {"path": source.name, "edits": [{"oldString": "original", "newString": "changed"}]})
            require(source.read_bytes() == original.replace(b"original", b"changed"), "edit did not write the expected bytes")
            aft.tool(route, "safety", {"op": "undo"})
            require(source.read_bytes() == original, "undo did not restore the original bytes")
            # On Windows this runs in Git Bash or, without Git, in PowerShell.
            reply = aft.tool(route, "bash", {"command": "echo shipped-command-ok", "timeout": 15000})
            result = reply.get("structuredContent", {})
            require(result.get("exit_code") == 0 and "shipped-command-ok" in text(reply), f"wrong command result: {reply!r}")
            reply = aft.tool(route, "search", {"query": NEEDLE, "pattern": NEEDLE})
            hits = reply.get("structuredContent", {}).get("results", [])
            require(any(Path(hit["file"]).name == source.name and hit["exact"] for hit in hits), f"missing exact search hit: {reply!r}")
    checks = "hello, runner bind, read" if read_only else "hello, runner bind, read, edit/undo, command, search"
    print(f"PASS AFT {aft.version}: {checks}, orderly shutdown")


def personal(binary, work, env):
    project = fixture(work)
    source = project / "fixture.py"
    source.write_text(f"def {NEEDLE}():\n    return 'original'\n", encoding="utf-8")
    with Broker(binary, work, env) as aft:
        runner = aft.bind(project, "shipped-aft", opencode=True)
        aft.tool(runner, "edit", {"path": source.name, "edits": [{"oldString": "original", "newString": "changed"}]})
        history = aft.tool(runner, "safety", {"op": "history", "path": str(source)})["structuredContent"]["entries"]
        require(len(history) == 1, f"runner edit did not leave one undo entry: {history!r}")
        chat = aft.bind(project, "shipped-aft", personal=True)
        reply = aft.tool(chat, "safety", {"op": "history", "path": str(source)})
        require(history[0]["backup_id"] in text(reply), f"personal chat could not see its undo history: {reply!r}")
    print(f"PASS AFT {aft.version}: hello, personal bind, rendered undo history, orderly shutdown")


def grammar(binary, work, env, *, offline):
    project = work / "project"
    config = project / ".cortexkit"
    config.mkdir()
    (config / "aft.jsonc").write_text('{"storage":{"cache_dir":null},"indexes":{"semantic":false}}',
                                     encoding="utf-8")
    with Broker(binary, work, env, offline=offline) as aft:
        route = aft.bind(project, "signed-outline")
        deadline = time.monotonic() + 40
        while True:
            remaining = deadline - time.monotonic()
            require(remaining > 0, "stored Luau grammar never became ready")
            try:
                reply = aft.tool(route, "outline", {"path": "smoke.luau"}, timeout=remaining)
                break
            except Refused as error:
                # The first Luau outline starts the stored grammar's background load.
                if error.code != "grammar_unavailable":
                    raise
                time.sleep(0.5)
        require("signed_outline_fixture" in text(reply), f"signed Luau outline missing fixture: {reply!r}")
    print("PASS Luau outline contains signed_outline_fixture")


def onnx(binary, work, env, runtime):
    project = fixture(work, semantic=True)
    (project / "app.ts").write_bytes(b"export function greetUser(name: string) {\n  return `hello ${name}`;\n}\n")
    user = Path(env["XDG_CONFIG_HOME"]) / "cortexkit"
    user.mkdir()
    (user / "aft.jsonc").write_text(json.dumps({
        "semantic": {"backend": "fastembed", "model": "all-MiniLM-L6-v2"},
        "search": {"rerank": {"backend": "off"}},
    }), encoding="utf-8")
    env["FASTEMBED_CACHE_DIR"] = str(Path(env["AFT_STORAGE_DIR"]) / "semantic/models")
    if runtime is not None:
        env["ORT_DYLIB_PATH"] = str(runtime.resolve(strict=True))
    # With no override, only AFT can populate this previously empty runtime directory.
    managed = Path(env["AFT_STORAGE_DIR"]) / "onnxruntime"
    with Broker(binary, work, env) as aft:
        # Only a main agent's chat starts search by meaning.
        aft.bind(project, "signed-onnx", personal=True)
        deadline = time.monotonic() + (180 if runtime is None else 120)
        roots = []
        while True:
            remaining = deadline - time.monotonic()
            require(remaining > 0, f"semantic index did not become ready: {roots!r}")
            health = aft.health(remaining)
            roots = health["roots"] or []
            require(len(roots) <= 1, f"unexpected semantic smoke roots: {roots!r}")
            if roots and roots[0].get("semantic_index", {}).get("status") == "ready":
                break
            time.sleep(0.5)
    if runtime is None:
        libraries = list(managed.glob("*/libonnxruntime.dylib"))
        require(len(libraries) == 1 and libraries[0].is_file(), f"expected one AFT-installed ONNX library in {managed}")
        print(libraries[0])
    else:
        print("aft subc: semantic_index ready")


def pictures(binary, work, env):
    """Apple's picture and text libraries behave differently in an app than in a
    program of its own: AFT's closed reader once crashed only there, so every
    scanned page came back empty from a signed app whose tests had all passed."""
    project = fixture(work)
    files = Path(__file__).resolve().parents[2] / "crates/aft-documents/tests"
    shutil.copyfile(files / "files/scans.pdf", project / "scans.pdf")
    shutil.copyfile(files / "fixtures/heic/card.heic", project / "card.heic")
    with Broker(binary, work, env) as aft:
        route = aft.bind(project, "app-pictures")
        reply = aft.tool(route, "read", {"path": "card.heic"}, timeout=60)
        require(any(part["type"] == "image" for part in reply["content"]), f"no picture from HEIC: {text_parts(reply)}")
        # Apple's text recognition can't run on a virtual Mac, such as GitHub's. Run
        # this by hand on a real Mac before a release.
        virtual = subprocess.check_output(["/usr/sbin/sysctl", "-n", "kern.hv_vmm_present"], text=True)
        if virtual.strip() == "1":
            print(f"PASS AFT {aft.version}: the app reads iPhone pictures")
            print("Scanned pages not tried: a virtual Mac can't recognise text.")
            return
        # The first use of Apple's text recognition on a computer loads its model.
        deadline = time.monotonic() + 240
        while True:
            remaining = deadline - time.monotonic()
            require(remaining > 0, f"no text from scanned pages: {text_parts(reply)}")
            reply = aft.tool(route, "read", {"path": "scans.pdf"}, timeout=remaining)
            if "Betrag 8732 Euro" in text_parts(reply):
                break
            time.sleep(2)
    print(f"PASS AFT {aft.version}: the app reads scanned pages and iPhone pictures")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("shipped", "read", "personal", "pictures", "grammar", "onnx-install", "onnx"))
    parser.add_argument("binary", type=Path)
    parser.add_argument("work", type=Path)
    parser.add_argument("--runtime", type=Path)
    parser.add_argument("--offline", action="store_true", help="block network access in the grammar smoke (macOS)")
    args = parser.parse_args()
    work = args.work.resolve()
    try:
        require(not args.offline or (args.mode == "grammar" and sys.platform == "darwin"),
                "--offline requires the grammar smoke on macOS")
        if args.mode not in ("grammar", "onnx"):
            work.mkdir(mode=0o700, parents=True, exist_ok=False)
        env = isolated_env(work)
        if args.mode == "grammar":
            grammar(args.binary, work, env, offline=args.offline)
        elif args.mode in ("onnx-install", "onnx"):
            require((args.runtime is None) == (args.mode == "onnx-install"), "only onnx requires --runtime")
            onnx(args.binary, work, env, args.runtime)
        elif args.mode == "personal":
            personal(args.binary, work, env)
        elif args.mode == "pictures":
            pictures(args.binary, work, env)
        else:
            shipped(args.binary, work, env, args.mode == "read")
    except (BrokerError, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"FAIL {args.mode}: {error}", file=sys.stderr)
        log = work / "subc-process.log"
        if log.is_file():
            print(log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
