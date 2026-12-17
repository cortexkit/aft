"""Finite-lived children in separate groups; no test-side signals needed."""

import os
from pathlib import Path
import sys
import time
import traceback

directory = Path(sys.argv[1])
names = ("first", "second")


def wait_for(predicate):
    # Also exit if the test fails and drops its temporary directory.
    deadline = time.monotonic() + 60
    while directory.is_dir() and time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.025)
    return False


def main():
    (directory / "root.pid").write_text(str(os.getpid()))
    (directory / "parent.pgid").write_text(str(os.getpgrp()))
    for name in names:
        if os.fork() != 0:
            continue
        os.setpgid(0, 0)
        (directory / (name + ".pgid")).write_text(str(os.getpgrp()))
        for fd in (0, 1, 2):
            os.close(fd)
        (directory / (name + ".pid.new")).write_text(str(os.getpid()))
        (directory / (name + ".pid.new")).rename(directory / (name + ".pid"))
        if wait_for((directory / "after-reply").is_file):
            (directory / (name + ".alive")).touch()
        os._exit(0)
    if not wait_for(lambda: all((directory / (name + ".pid")).is_file() for name in names)):
        raise TimeoutError("escaped children did not register")
    (directory / "ready").touch()
    if sys.argv[2] == "detach":
        # Let the test record both children while their original parent is alive.
        if not wait_for((directory / "detach").is_file):
            raise TimeoutError("test did not release the parent to detach")
        return
    os.wait()
    os.wait()


try:
    main()
except Exception:
    # Children cannot rely on stderr after they detach from AFT's output pipes.
    if directory.is_dir():
        (directory / f"error-{os.getpid()}.txt").write_text(traceback.format_exc())
    raise
