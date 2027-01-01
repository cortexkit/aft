#!/usr/bin/env python3
"""Exercise a published AFT installation's upgrade and database-only rollback."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import queue
import re
import sqlite3
import subprocess
import sys
import threading
import time
from typing import Any

from lib.shipped_aft import Broker, BrokerError, Refused


HOME_DIRS = {
    "HOME": "home", "USERPROFILE": "home", "XDG_CONFIG_HOME": "config", "XDG_DATA_HOME": "data",
    "XDG_STATE_HOME": "state", "XDG_CACHE_HOME": "cache", "XDG_RUNTIME_DIR": "run", "APPDATA": "appdata",
    "LOCALAPPDATA": "localappdata", "TMPDIR": "tmp", "TEMP": "tmp", "TMP": "tmp",
}
BAD_FORMAT = re.compile(r"storage_requires_newer_reader|unsupported_persisted_format|incompatible with this build|"
                        r"requires a newer (?:build|version)|(?:cannot|failed to) read .*"
                        r"(?:backup|checkpoint|task metadata|reader.floor|database)", re.IGNORECASE)
TOKEN = "step_public_release_needle"
SOURCE = f"def public_target():\n    return '{TOKEN}'\n\ndef public_caller():\n    return public_target()\n"


class Failed(Exception):
    pass


class Checks:
    def __init__(self):
        self.passed = 0
        self.phase = "setup"

    def equal(self, name, expected, actual):
        if expected != actual:
            raise Failed(f"{name}: expected {expected!r}; got {actual!r}")
        self.passed += 1
        print(f"PASS {self.phase}: {name}", flush=True)

    def skip(self, name, reason):
        print(f"SKIP {self.phase}: {name}: {reason}", flush=True)


def isolated_environment(root: Path) -> dict[str, str]:
    real_home = Path.home().resolve()
    real = {real_home, *(Path(os.environ[key]).resolve() for key in HOME_DIRS if os.environ.get(key))}
    if os.name != "nt":
        import pwd
        real.add(Path(pwd.getpwuid(os.getuid()).pw_dir).resolve())
        # AFT omits undo backups for projects under the platform's system temp roots.
        for temporary in ("/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp", "/var/folders", "/private/var/folders"):
            if root.is_relative_to(Path(temporary).resolve()):
                raise ValueError(f"work folder is under system temp ({temporary}); AFT would not keep undo backups")
    # Also protect the conventional locations when no override is set in the parent.
    real.update(real_home / sub for sub in (".config", ".local/share", ".local/state", ".cache", "AppData"))
    if any(path == root or path.is_relative_to(root) for path in real):
        raise ValueError(f"work folder overlaps a real home/config/data/temp directory: {root}")
    if os.pathsep in str(root):
        raise ValueError(f"work folder cannot be represented in GIT_CEILING_DIRECTORIES: {root}")
    root.mkdir(mode=0o700, parents=True, exist_ok=False)
    # Do not inherit settings overrides, daemon discovery, Git config or credentials.
    keep = {"PATH", "LANG", "LC_ALL", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "OS"}
    env = {key: value for key, value in os.environ.items() if key.upper() in keep}
    for key, rel in HOME_DIRS.items():
        path = (root / rel).resolve()
        if path in real or not path.is_relative_to(root):
            raise ValueError(f"{key} would escape the scratch environment: {path}")
        path.mkdir(mode=0o700, exist_ok=True)
        env[key] = str(path)
    # CI runs from a checkout. The plain project must not inherit that checkout
    # as its repository, while the two projects with their own .git still bind.
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0",
               GIT_CEILING_DIRECTORIES=str(root), AFT_STORAGE_DIR=str(root / "store"))
    return env


class CheckedProgram:
    checks: Checks

    def send(self, command, session=None, **fields) -> dict[str, Any]:
        raise NotImplementedError

    def ok(self, label, command, session=None, **fields):
        response = self.send(command, session, **fields)
        self.checks.equal(label + " accepts " + command, True,
                          True if response.get("success") is True else response)
        return {key: value for key, value in response.items() if key not in ("id", "success")}


class Program(CheckedProgram):
    """The previously published 0.x program still accepts stdin requests."""

    def __init__(self, path: Path, root: Path, env: dict, checks: Checks):
        self.frames: queue.Queue = queue.Queue()
        self.notices: list[dict] = []
        self.id = 0
        self.checks = checks
        self.stderr_path = root / f"{checks.phase}.stderr"
        with self.stderr_path.open("xb") as stderr:
            self.proc = subprocess.Popen([path], cwd=root, env=env, stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, stderr=stderr, text=True, encoding="utf-8")
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.stdin, self.stdout = self.proc.stdin, self.proc.stdout
        self.log_path = Path(env["AFT_STORAGE_DIR"]) / f"logs/aft-{self.proc.pid}.log"
        self.reader = threading.Thread(target=self.read_frames, daemon=True)
        self.reader.start()

    def read_frames(self):
        try:
            for line in self.stdout:
                self.frames.put(json.loads(line))
        except (ValueError, OSError) as error:
            self.frames.put(error)
        finally:
            self.frames.put(None)

    def send(self, command, session=None, **fields) -> dict[str, Any]:
        self.id += 1
        request = dict(id=str(self.id), command=command, **fields)
        if session is not None:
            request["session_id"] = session
        try:
            self.stdin.write(json.dumps(request) + "\n")
            self.stdin.flush()
            deadline = time.monotonic() + 40
            while True:
                response = self.frames.get(timeout=max(0, deadline - time.monotonic()))
                if not isinstance(response, dict):
                    raise Failed(f"{request}: expected a reply; got {response!r}; stderr: {self.stderr()}")
                if response.get("id") == request["id"] and "success" in response:
                    return response
                self.notices.append(response)
        except (queue.Empty, BrokenPipeError) as error:
            raise Failed(f"{request}: expected a reply; got {error!r}; stderr: {self.stderr()}") from error

    def stderr(self):
        return self.stderr_path.read_text(encoding="utf-8", errors="replace")

    def __enter__(self):
        return self

    def __exit__(self, typ, _exc, _trace):
        try:
            self.stdin.close()
        except BrokenPipeError:
            pass
        try:
            code = self.proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
            code = "did not exit after closing stdin"
        self.reader.join(timeout=3)
        self.stdout.close()
        while not self.frames.empty():
            notice = self.frames.get_nowait()
            if notice is not None:
                self.notices.append(notice)
        if typ is None:
            self.checks.equal("exits after closing stdin", 0, code)
            self.checks.equal("remaining stdout frames are JSON objects", [],
                              [repr(item) for item in self.notices if not isinstance(item, dict)])
            log = self.log_path.read_text(encoding="utf-8", errors="replace") if self.log_path.is_file() else ""
            self.checks.equal("no persisted-data refusal in logs or in notifications", [],
                              [line for line in (self.stderr() + "\n" + log + "\n" + json.dumps(self.notices, default=str)).splitlines()
                               if BAD_FORMAT.search(line)])


class ServiceProgram(CheckedProgram):
    # Status is not advertised, but the service still accepts its exact shipped pin.
    STATUS_PIN = "tp1:status:99334726611ccf58a148b0814696bfa6fe08c1b2d027e946beccf5a74331c9aa:1"

    def __init__(self, path, root, env, checks):
        work = root / checks.phase
        work.mkdir()
        self.broker = Broker(path, work, env)
        self.checks = checks
        self.routes = {}

    def __enter__(self):
        self.broker.__enter__()
        return self

    def __exit__(self, typ, exc, trace):
        self.broker.__exit__(typ, exc, trace)
        if typ is None:
            path = self.broker.log_path
            diagnostics = path.read_text(encoding="utf-8", errors="replace") + "\n" + json.dumps(self.broker.notices)
            self.checks.equal("no persisted-data refusal in service logs or notices", [],
                              [line for line in diagnostics.splitlines() if BAD_FORMAT.search(line)])

    def bind(self, project, session, *, personal=False):
        key = (project, session, personal)
        if key not in self.routes:
            self.routes[key] = self.broker.bind(project, session, personal=personal, opencode=not task_session(session))
        self.routes[session] = self.routes[key]

    def send(self, command, session=None, **fields) -> dict[str, Any]:
        if command == "version":
            return dict(success=True, version=self.broker.version)
        pin = None
        if command == "status":
            name, arguments, pin = "status", {}, self.STATUS_PIN
        elif command in ("write", "read", "outline"):
            name, arguments = command, {"path": fields.pop("file"), **fields}
        elif command == "zoom":
            name, arguments = "zoom", {"batch": [{"target": fields["file"], "symbols": fields["symbol"]}]}
        elif command == "tool_call":
            name, arguments = fields["name"], fields["arguments"]
        elif command == "callers":
            name, arguments = "callgraph", {"op": "callers", "path": fields.pop("file"), **fields}
        elif command == "grep":
            name, arguments = "grep", fields
        elif command in ("checkpoint", "restore_checkpoint", "undo", "edit_history", "list_checkpoints"):
            op = {"restore_checkpoint": "restore", "edit_history": "history", "list_checkpoints": "list"}.get(command, command)
            if "file" in fields:
                fields["path"] = fields.pop("file")
            name, arguments = "safety", {"op": op, **fields}
        elif command == "edit_match":
            name, arguments = "edit", {"path": fields["file"], "edits": [
                {"oldString": fields["match"], "newString": fields["replacement"]}]}
        elif command == "apply_patch":
            name, arguments = "patch", {"patchText": fields["params"]["patch_text"]}
        elif command == "delete_file":
            name, arguments = "delete", {"files": [fields["file"]]}
        elif command == "move_file":
            name, arguments = "move", {"path": fields["file"], "destination": fields["destination"]}
        elif command == "bash":
            arguments = dict(fields["params"])
            # A chat's bash tool runs Git Bash on Windows when Git is installed,
            # and PowerShell otherwise; the caller can't choose.
            name = "bash"
            arguments.pop("shell", None)
            del arguments["permissions_granted"]  # The runner has its own sandbox policy.
        elif command == "bash_status":
            # A capped status preview can omit even the first line. Read the
            # fixture's small command output from its stored stream instead.
            name, arguments = "bash_status", {"taskId": fields["params"]["task_id"], "outputOffset": 0}
        else:
            raise Failed(f"no service operation for {command}")
        try:
            reply = self.broker.tool(self.routes[session], name, arguments, schema_pin=pin)
        except Refused as error:
            return dict(success=False, code=error.code, message=error.message, data=error.data)
        data = reply.get("structuredContent", {}).copy()
        if command == "zoom":
            entries = data.get("targets", [])
            if len(entries) != 1 or entries[0]["name"] != fields["symbol"]:
                raise Failed(f"{session}: expected one zoom answer for {fields['symbol']}: {reply!r}")
            return entries[0]["response"]
        if command == "outline" and "text" not in data:
            data["text"] = "\n".join(part["text"] for part in reply["content"])
        return {**data, "success": True}


def task_session(session):
    return session in ("step-tasks", "step-task-control")


def jsonc(path: Path, comment: str, values: dict):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"// {comment}\n" + json.dumps(values, indent=2) + "\n", encoding="utf-8")


def prepare(root: Path, env: dict):
    user = Path(env["XDG_CONFIG_HOME"]) / "cortexkit/aft.jsonc"
    jsonc(user, "Settings kept between installations.", {
        "sandbox": {"profile": {"head": "off", "worker": "strict"}, "read_deny": [str(root / "git/denied")]},
        "bash": {"env": {"FIXTURE_GREETING": "old-release-environment"},
                 "background": True, "rewrite": False, "compress": False},
        "lsp": {"diagnostics_on_edit": False},
        "indexes": {"semantic": False, "trigram": True, "callgraph": True},
        "file_access": {"outside_project": "ask"},
        "format_on_edit": False,
        "validate_on_edit": "full",
    })
    git_root, linked, plain = (root / name for name in ("git", "linked", "plain"))
    git_root.mkdir()
    plain.mkdir()

    def git(*args):
        result = subprocess.run(["git", *args], cwd=git_root, env=env, capture_output=True, text=True, timeout=20)
        if result.returncode:
            raise Failed(f"git {args}: expected exit 0; got {result.returncode}: {result.stderr}")

    git("init", "-q")
    (git_root / "sample.py").write_bytes(SOURCE.encode())
    git("add", "sample.py")
    git("-c", "user.name=AFT Fixture", "-c", "user.email=aft@example.invalid", "commit", "-qm", "Initial project")
    git("worktree", "add", "-qb", "linked-fixture", str(linked))
    discovery = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=plain, env={**env, "LC_ALL": "C"},
                               capture_output=True, text=True, timeout=20)
    if discovery.returncode != 128 or "not a git repository" not in discovery.stderr:
        raise Failed(f"plain fixture must be outside Git discovery; got {discovery.stdout!r} {discovery.stderr!r}")
    (plain / "sample.py").write_bytes(SOURCE.encode())
    for path in (git_root, linked, plain):
        jsonc(path / ".cortexkit/aft.jsonc", "Project-level editing preferences.", {"validate_on_edit": "syntax"})
    (git_root / "denied").mkdir()
    (git_root / "denied/private.txt").write_bytes(b"not visible to AFT\n")
    return user, (git_root, linked, plain)


def configure(aft: CheckedProgram, project: Path, user: Path, session: str, *, personal=False):
    if isinstance(aft, ServiceProgram):
        aft.bind(project, session, personal=personal)
        reply = {}
    else:
        reply = aft.ok(session, "configure", session, harness="runner" if task_session(session) else "opencode",
                       project_root=str(project), cortexkit_user_config_path=str(user))
        aft.checks.equal(f"{session} rejected config keys", [], reply.get("config_dropped_keys", []))
    status = aft.ok(session, "status", session)
    # The old program keeps one active project; the service keeps one per route.
    aft.checks.equal(f"{session} reports the project just bound", project, Path(status["project_root"]).resolve())
    aft.checks.equal(f"{session} uses the isolated storage", project.parent / "store",
                     Path(status["storage_dir"]).resolve())
    aft.checks.equal(f"{session} data readable at configure and status", False,
                     bool(BAD_FORMAT.search(json.dumps((reply, status)))))
    # Status does not export the whole resolved config. Compare all of its
    # features, not just the keys we set; runtime counters, versions, index-build
    # progress and the number of detected LSP servers are not settings.
    features = status["features"]
    for key, expected in {"format_on_edit": False, "validate_on_edit": "syntax", "semantic_search": False,
                          "search_index": True, "callgraph_store": True, "backup": True}.items():
        aft.checks.equal(f"{session} effective {key}", expected, features.get(key))
    return features


def write(aft, session, path, content):
    aft.ok(f"{session}/{path.name}", "write", session, file=str(path), content=content)


def files_match(aft, project, label, expected):
    # Looking up a path by name does not prove a case-only rename on a case-insensitive disk.
    names = {path.name for path in project.iterdir()}
    actual = {name: (project / name).read_bytes() if name in names else None for name in expected}
    aft.checks.equal(f"{project.parent.name}/{project.name} {label} exact file names and bytes", expected, actual)


def seed(aft, directory, session, case_rename):
    directory.mkdir()
    contents = {"edited.txt": b"before edit\n", "patch-a.txt": b"before A\n", "patch-b.txt": b"before B\n",
                "deleted.txt": b"recover me\n", "move-source.txt": b"move me\n", "checkpoint.txt": b"safe bytes\n"}
    if case_rename:
        contents["Case.txt"] = b"rename my case\n"
    for name, value in contents.items():
        write(aft, session, directory / name, value.decode())
    aft.ok(session, "checkpoint", session, name="before-update", files=[str(directory / "checkpoint.txt")])
    write(aft, session, directory / "checkpoint.txt", "after checkpoint\n")
    aft.ok(session, "edit_match", session, file=str(directory / "edited.txt"),
           match="before edit", replacement="after edit")
    write(aft, session, directory / "created.txt", "new bytes\n")
    patch = "*** Begin Patch\n" + "".join(
        f"*** Update File: {directory.name}/patch-{letter.lower()}.txt\n@@\n-before {letter}\n+after {letter}\n" for letter in "AB"
    ) + "*** End Patch"
    aft.ok(session, "apply_patch", session, params={"patch_text": patch})
    aft.ok(session, "delete_file", session, file=str(directory / "deleted.txt"))
    aft.ok(session, "move_file", session, file=str(directory / "move-source.txt"), destination=str(directory / "moved.txt"))
    if case_rename:
        aft.ok(session, "move_file", session, file=str(directory / "Case.txt"), destination=str(directory / "case.txt"))
    files_match(aft, directory, "seed", {
        "edited.txt": b"after edit\n", "created.txt": b"new bytes\n", "patch-a.txt": b"after A\n",
        "patch-b.txt": b"after B\n", "deleted.txt": None, "move-source.txt": None, "moved.txt": b"move me\n",
        "checkpoint.txt": b"after checkpoint\n",
        **({"Case.txt": None, "case.txt": b"rename my case\n"} if case_rename else {}),
    })


CASE_NAMES = ("Case.txt", "case.txt")


def inventory(aft, directory, session, case_rename, previous=None):
    """The undo entries and checkpoints of one cohort, compared with `previous` when given.

    AFT 0.75.0 undoes a case-only rename but lists no history under either of its
    names, so these two may be empty as long as no entry that was listed is lost.
    """
    paths = ["edited.txt", "created.txt", "patch-a.txt", "patch-b.txt", "deleted.txt", "move-source.txt",
             "moved.txt", "checkpoint.txt"]
    if case_rename:
        paths += CASE_NAMES
    histories = {}
    for path in paths:
        reply = aft.send("edit_history", session, file=str(directory / path))
        if reply.get("success") is not True or not isinstance(reply.get("entries"), list):
            raise Failed(f"{session}/{path}: expected undo entries; got {reply!r}")
        histories[path] = reply["entries"]
    checkpoints = aft.ok(session, "list_checkpoints", session)["checkpoints"]
    aft.checks.equal(f"{session} has its checkpoint", ["before-update"], [cp["name"] for cp in checkpoints])
    aft.checks.equal(f"{session} has undo history for each edit kind", [],
                     [path for path in paths if not histories[path] and path not in CASE_NAMES])
    if previous is not None:
        old_histories, old_checkpoints = previous
        unlisted = [name for name in CASE_NAMES if old_histories.get(name) == []]
        aft.checks.equal(f"{session} keeps every undo entry and checkpoint", (old_histories, old_checkpoints),
                         ({**histories, **{name: [] for name in unlisted}}, checkpoints))
    return histories, checkpoints


def undo_fixture(aft, directory, session, case_rename):
    steps = [
        ("move", {"move-source.txt": b"move me\n", "moved.txt": None}),
        ("delete", {"deleted.txt": b"recover me\n"}),
        ("two-file patch", {"patch-a.txt": b"before A\n", "patch-b.txt": b"before B\n"}),
        ("file creation", {"created.txt": None}),
        ("edit", {"edited.txt": b"before edit\n"}),
    ]
    if case_rename:
        steps.insert(0, ("case-only rename", {"Case.txt": b"rename my case\n", "case.txt": None}))
    for kind, after in steps:
        aft.ok(f"{session} {kind}", "undo", session)
        files_match(aft, directory, kind + " undo", after)
    aft.ok(session, "restore_checkpoint", session, name="before-update")
    files_match(aft, directory, "restored checkpoint", {"checkpoint.txt": b"safe bytes\n"})


def wait_reply(aft, command, session, label, predicate, **fields):
    deadline = time.monotonic() + 30
    while True:
        reply = aft.send(command, session, **fields)
        if reply.get("success") is True and predicate(reply):
            aft.checks.equal(label, True, True)
            return reply
        if time.monotonic() >= deadline:
            raise Failed(f"{session}: expected {label}; last {command} reply was {reply!r}")
        time.sleep(0.15)


def answers(aft, project, session):
    # The text index can be built on the first query rather than at configure time.
    grep = aft.ok(session, "grep", session, pattern=TOKEN)
    wait_reply(aft, "status", session, "text index is ready",
               lambda reply: reply.get("search_index", {}).get("status") == "ready")
    source = str(project / "sample.py")
    search = aft.ok(session, "tool_call", session, name="search", arguments={"query": TOKEN})
    exact = [(Path(hit["file"]).name, hit.get("start_line"), hit.get("end_line"))
             for hit in search.get("results", []) if hit.get("exact")]
    aft.checks.equal(f"{session} exact search result file", ["sample.py"], [file for file, _, _ in exact])
    aft.checks.equal(f"{session} grep match count", 1, grep.get("total_matches"))
    aft.checks.equal(f"{session} grep match contains the literal", True, TOKEN in json.dumps(grep["matches"]))
    # The status bar comes with whichever answer is the first after a count changes.
    outline = aft.ok(session, "outline", session, file=source)["text"]
    outline = re.sub(r"\[AFT [^\]\n]*\]\s*$", "", outline).rstrip()
    for symbol in ("public_target", "public_caller"):
        aft.checks.equal(f"{session} outline contains {symbol}", True, symbol in outline)
    zoom = aft.ok(session, "zoom", session, file=source, symbol="public_target")["content"]
    aft.checks.equal(f"{session} zoom contains the target body", True, f"return '{TOKEN}'" in zoom)
    graph = aft.ok(session, "callers", session, file=source, symbol="public_target", depth=1)
    aft.checks.equal(f"{session} caller count", 1, graph.get("total_callers"))
    aft.checks.equal(f"{session} caller is public_caller", True, "public_caller" in json.dumps(graph["callers"]))
    return {"search": exact, "grep": grep["matches"], "outline": outline, "zoom": zoom, "callers": graph["callers"]}


def launch(aft, session, label, command, timeout):
    params = {"command": command, "background": True, "timeout": timeout, "permissions_granted": [command]}
    if os.name == "nt":
        params["shell"] = "powershell"
    reply = aft.ok(label, "bash", session, params=params)
    return reply["task_id"]


def task_output(reply):
    return reply.get("output_page_text", reply.get("output_preview", ""))


def seed_tasks(aft, session):
    if os.name == "nt":
        commands = ["Write-Output $env:FIXTURE_GREETING", "Start-Sleep -Seconds 20",
                    "Write-Output still-running; for ($i=0; $i -lt 100; $i++) { "
                    "if (Test-Path finish-running) { Write-Output finished-on-request; exit 0 }; "
                    "Start-Sleep -Milliseconds 500 }; exit 39"]
    else:
        commands = ['printf "%s\\n" "$FIXTURE_GREETING"', "sleep 20",
                    "echo still-running; i=0; while [ \"$i\" -lt 100 ]; do "
                    "if [ -f finish-running ]; then echo finished-on-request; exit 0; fi; "
                    "sleep 0.5; i=$((i+1)); done; exit 39"]
    finished = launch(aft, session, "finished command", commands[0], 15000)
    done = wait_reply(aft, "bash_status", session, "finished command completed",
                      lambda r: r.get("status") == "completed", params={"task_id": finished})
    aft.checks.equal("configured environment reached the process", "old-release-environment", task_output(done).strip())
    timed = launch(aft, session, "timed command", commands[1], 2000)
    wait_reply(aft, "bash_status", session, "command reached its time limit",
               lambda r: r.get("status") == "timed_out", params={"task_id": timed})
    running = launch(aft, session, "interrupted command", commands[2], 55000)
    wait_reply(aft, "bash_status", session, "command running at update",
               lambda r: r.get("status") == "running" and "still-running" in task_output(r),
               params={"task_id": running})
    return finished, timed, running


def check_tasks(aft, project, user, session, tasks):
    finished, timed, running = tasks
    # Configure can acknowledge the project before old task records become readable.
    # A missing record stays a failure if it cannot be read within the budget.
    def recovered(label, task_id):
        return wait_reply(aft, "bash_status", session, label, lambda reply: True, params={"task_id": task_id})

    done = recovered("old finished command is readable", finished)
    aft.checks.equal("old command state, exit and output", ("completed", 0, "old-release-environment"),
                     (done.get("status"), done.get("exit_code"), task_output(done).strip()))
    status = recovered("old timed command is readable", timed)
    aft.checks.equal("old command time limit is still recorded", "timed_out", status.get("status"))
    status = recovered("interrupted old command is readable", running)
    actual = status.get("status")
    if actual == "running":
        # A stale PID or a record stuck on Running cannot acknowledge this file.
        # Use another session so the marker does not become the next undo step.
        control = "step-task-control"
        configure(aft, project, user, control)
        write(aft, control, project / "finish-running", "finish\n")
        wait_reply(aft, "bash_status", session, "reattached process acknowledges and finishes",
                   lambda r: r.get("status") == "completed" and r.get("exit_code") == 0
                   and "finished-on-request" in task_output(r), params={"task_id": running})
    else:
        aft.checks.equal(f"interrupted run reports an honest terminal state ({actual})", True,
                         True if actual in ("killed", "fate_unknown") and status.get("exit_code") != 0 else status)
    aft.checks.equal("interrupted run kept its output", True, "still-running" in task_output(status))


def check_read_deny(aft, project, session):
    denied = aft.send("read", session, file=str(project / "denied/private.txt"))
    aft.checks.equal("configured read_deny protects fixture data", (False, "denied_floor"),
                     (denied.get("success"), denied.get("code")))


def save_database(database: Path, copy: Path):
    # The installer copies a consistent SQLite snapshot, not the live WAL or
    # any of AFT's loose files. This is the only direct access to database data.
    if not database.is_file():
        raise ValueError(f"expected AFT to create {database}")
    source = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)
    destination = sqlite3.connect(copy)
    try:
        source.backup(destination)
    finally:
        destination.close()
        source.close()


def restore_database(database: Path, copy: Path):
    for suffix in ("-wal", "-shm", "-journal"):
        database.with_name(database.name + suffix).unlink(missing_ok=True)
    copy.replace(database)


def check_rollback_floor(old, root, env, checks):
    floor = root / "store/format-floor.json"
    if not floor.exists():
        return
    floors = json.loads(floor.read_bytes())["floors"]
    if not floors:
        return
    formats = json.loads(subprocess.check_output([old, "--formats"], cwd=root, env=env, timeout=15))["stores"]
    for name, minimum in sorted(floors.items()):
        checks.equal(f"rollback allowed by format-floor for {name}", True,
                     True if formats.get(name, 0) >= minimum else {"floor": minimum, "old supports": formats.get(name)})


def check_case_rename(root: Path):
    source, dest = root / "CaseProbe", root / "caseprobe"
    source.touch(exist_ok=False)
    try:
        source.rename(dest)
        return dest.name in {p.name for p in root.iterdir()}
    except OSError:
        return False
    finally:
        source.unlink(missing_ok=True)
        dest.unlink(missing_ok=True)


def rehearse(old: Path, new: Path, root: Path, checks: Checks):
    env = isolated_environment(root)
    formats = json.loads(subprocess.check_output([old, "--formats"], cwd=root, env=env, timeout=15))
    previous = Program if formats["version"].startswith("0.") else ServiceProgram
    case = check_case_rename(root)
    if not case:
        checks.skip("case-only rename", "this filesystem refused a case-only rename outside AFT")
    user, projects = prepare(root, env)
    database, copy = root / "store/aft.db", root / "rollback.db"
    old_features, old_answers, old_entries = {}, {}, {}

    # One cohort is consumed by the forward undo assertions; the other stays
    # untouched until rollback so the old binary must recover genuinely old work.
    checks.phase = "A-old"
    with previous(old, root, env, checks) as aft:
        version = aft.ok("old program", "version")["version"]
        print(f"INFO A-old: AFT {version}", flush=True)
        for project in projects:
            for cohort in ("forward", "rollback"):
                session = f"step-{project.name}-{cohort}"
                old_features[session] = configure(aft, project, user, session)
                seed(aft, project / cohort, session, case)
                old_entries[session] = inventory(aft, project / cohort, session, case)
            old_answers[project] = answers(aft, project, f"step-{project.name}-forward")
        main_session = "step-tasks"
        old_features[main_session] = configure(aft, projects[0], user, main_session)
        checks.equal("Git settings on return to the command project", old_features["step-git-forward"],
                     old_features[main_session])
        check_read_deny(aft, projects[0], main_session)
        checks.skip("saved folder grant", "standalone can query a saved grant but cannot record a person's approval")
        tasks = seed_tasks(aft, main_session)
    save_database(database, copy)

    checks.phase = "B-new"
    with ServiceProgram(new, root, env, checks) as aft:
        version = aft.ok("new program", "version")["version"]
        print(f"INFO B-new: AFT {version}", flush=True)
        checks.equal(f"{main_session} effective settings reported in status", old_features[main_session],
                     configure(aft, projects[0], user, main_session))
        # Inspect the interrupted process as soon as its project is bound.
        check_tasks(aft, projects[0], user, main_session, tasks)
        check_read_deny(aft, projects[0], main_session)
        # Git Bash and PowerShell both understand this line.
        greeting = f"{Path(sys.executable).as_posix()} -c \"import os; print(os.environ['FIXTURE_GREETING'])\""
        task = launch(aft, main_session, "new command with old settings", greeting, 15000)
        done = wait_reply(aft, "bash_status", main_session, "new command completed",
                          lambda r: r.get("status") == "completed", params={"task_id": task})
        checks.equal("new process uses saved bash.env", "old-release-environment", task_output(done).strip())
        personal_session = "step-git-forward"
        personal_dir = projects[0] / "forward"
        aft.bind(projects[0], personal_session, personal=True)
        history_name = "edited.txt"
        personal_result = aft.broker.tool(aft.routes[personal_session], "safety",
                                          {"op": "history", "path": str(personal_dir / history_name)})
        rendered = "\n".join(part["text"] for part in personal_result["content"])
        backup_ids = [entry["backup_id"] for entry in old_entries[personal_session][0][history_name]]
        seen_ids = re.findall(r"^\d+\. (\S+)", rendered, re.MULTILINE)
        checks.equal("OpenCode 2 personal chat sees the previous program's undo history", backup_ids,
                     seen_ids if seen_ids == backup_ids else {"ids": seen_ids, "reply": personal_result})
        for project in projects:
            for cohort in ("forward", "rollback"):
                session = f"step-{project.name}-{cohort}"
                if session != main_session:
                    checks.equal(f"{session} effective settings reported in status", old_features[session],
                                 configure(aft, project, user, session))
                inventory(aft, project / cohort, session, case, old_entries[session])
        for project in projects:
            session = f"step-{project.name}-forward"
            configure(aft, project, user, session)
            for name, actual in answers(aft, project, session).items():
                checks.equal(f"{session} {name} answer after upgrade", old_answers[project][name], actual)
            undo_fixture(aft, project / "forward", session, case)
        configure(aft, projects[0], user, personal_session)
        live_file = personal_dir / "written-after-update.txt"
        write(aft, personal_session, live_file, "written by the candidate\n")
        live_history = aft.ok("candidate undo history", "edit_history", personal_session, file=str(live_file))["entries"]
        checks.equal("candidate persisted its new write in the same session", True, bool(live_history))

    checks.phase = "C-live-reopen"
    check_rollback_floor(old, root, env, checks)
    with previous(old, root, env, checks) as aft:
        configure(aft, projects[0], user, personal_session)
        result = aft.ok("candidate file", "read", personal_session, file=str(live_file))
        checks.equal("old program reads the new file without restoring the database", True,
                     "written by the candidate" in json.dumps(result))
        result = aft.ok("candidate history", "edit_history", personal_session, file=str(live_file))
        checks.equal("old program reads the candidate's new undo history", live_history, result["entries"])

    checks.phase = "D-rollback"
    restore_database(database, copy)
    with previous(old, root, env, checks) as aft:
        aft.ok("restored program", "version")
        for project in projects:
            session = f"step-{project.name}-rollback"
            checks.equal(f"{session} settings after database rollback", old_features[session],
                         configure(aft, project, user, session))
            inventory(aft, project / "rollback", session, case, old_entries[session])
            undo_fixture(aft, project / "rollback", session, case)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path, help="the last public program")
    parser.add_argument("new", type=Path, help="the candidate program")
    parser.add_argument("work", type=Path, help="a fresh work folder outside the system temp directories")
    args = parser.parse_args()
    checks = Checks()
    try:
        old, new, work = args.old.resolve(strict=True), args.new.resolve(strict=True), args.work.resolve()
        checks.equal("programs are distinct files", False, old.samefile(new))
        rehearse(old, new, work, checks)
    except (Failed, BrokerError, OSError, ValueError, KeyError, TypeError, sqlite3.Error, subprocess.SubprocessError) as error:
        print(f"FAIL {checks.phase}: {error}", flush=True)
        print(f"SUMMARY: {checks.passed} passed, 1 failed", flush=True)
        return 1
    print(f"SUMMARY: {checks.passed} passed, 0 failed", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
