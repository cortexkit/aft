import os
import re
import subprocess
import sys
import tempfile
from fcntl import F_DUPFD_CLOEXEC, fcntl
from collections import Counter
from pathlib import Path


def wrapper_bytes(source):
    # PAYLOAD_WRAPPER uses two raw strings with a Linux-only macro in between.
    const = source.split(b"const PAYLOAD_WRAPPER: &[u8] = concat!(", 1)[1]
    const = const.split(b".as_bytes();", 1)[0]
    chunks = re.fullmatch(
        rb'\s*r#"(.*?)"#,\s*shell_oom_priority!\("(?:[^"\\]|\\.)*"\),\s*r#"(.*?)"#\s*\)\s*',
        const,
        re.DOTALL,
    )
    assert chunks is not None, "wrapper Rust literal layout changed"
    return b"".join(chunks.groups())


def run_wrapper(wrapper, payload, directory, *, trace=False):
    exit_path = directory / "exit"
    failure_path = directory / "failure"
    status_path = directory / "pipeline-status"
    with exit_path.open("wb") as exit_file, failure_path.open("wb") as failure_file:
        # Like apply_marker_fd_allowlist, duplicate the sources before writing
        # either low descriptor, since the originals can overlap the targets.
        exit_copy = fcntl(exit_file.fileno(), F_DUPFD_CLOEXEC, 6)
        failure_copy = fcntl(failure_file.fileno(), F_DUPFD_CLOEXEC, 6)

        def place_markers():
            os.dup2(exit_copy, 3)
            os.dup2(failure_copy, 4)

        env = os.environ.copy()
        if trace:
            env["SHELLOPTS"] = "xtrace"
        try:
            result = subprocess.run(
                ("/bin/sh", "-c", wrapper, "aft-payload-wrapper", "/bin/bash", payload,
                 "3", str(status_path), "bash"),
                stdin=subprocess.DEVNULL, capture_output=True, pass_fds=(3, 4), env=env,
                preexec_fn=place_markers, timeout=30,
            )
        finally:
            os.close(exit_copy)
            os.close(failure_copy)
    snapshot = status_path.read_bytes() if status_path.is_file() else None
    return result.returncode, result.stdout, result.stderr, exit_path.read_bytes(), snapshot


def describe(result):
    rc, stdout, stderr, marker, snapshot = result
    return f"rc={rc} stdout={stdout!r} marker={marker!r} snapshot={snapshot!r} stderr={stderr!r}"


label, scratch_arg, iterations_arg = sys.argv[1:]
scratch = Path(scratch_arg).resolve()
scratch.mkdir(parents=True, exist_ok=True)
iterations = int(iterations_arg)
wrapper = wrapper_bytes(Path("crates/aft-shell/src/bash_background/process.rs").read_bytes())
payloads = {
    "! false | true": b"1\n0\n",
    "false | true": b"1\n0\n",
    "time true | cat": b"0\n0\n",
}
print(f"{label}: wrapper bytes={len(wrapper)} iterations per payload={iterations}", flush=True)
for payload, expected in payloads.items():
    outcomes = Counter()
    for iteration in range(1, iterations + 1):
        with tempfile.TemporaryDirectory(dir=scratch) as name:
            result = run_wrapper(wrapper, payload, Path(name))
        rc, stdout, _, marker, snapshot = result
        outcome = (
            "bad_semantics" if (rc, stdout, marker) != (0, b"", b"0") else
            "unpublished" if snapshot is None else
            "bad_snapshot" if snapshot != expected else "ok"
        )
        outcomes[outcome] += 1
        if outcome != "ok" and outcomes[outcome] <= 3:
            print(f"{label} {payload!r} iteration {iteration}: {describe(result)}", flush=True)
        if iteration % 100 == 0:
            print(f"{label} {payload!r} {iteration}/{iterations}: {dict(outcomes)}", flush=True)
    print(f"{label} {payload!r} total {iterations}: {dict(outcomes)}", flush=True)

with tempfile.TemporaryDirectory(dir=scratch) as name:
    traced = run_wrapper(wrapper, "! false | true", Path(name), trace=True)
print(f"{label} representative trace: {describe(traced)}", flush=True)
