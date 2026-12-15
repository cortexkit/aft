"""Finite-lived children in separate groups; no test-side signals needed."""

import os
from pathlib import Path
import sys
import time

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
    sys.exit(1)
(directory / "ready").touch()
if sys.argv[2] == "detach":
    # Let the test record both children while their original parent is alive.
    sys.exit(0 if wait_for((directory / "detach").is_file) else 1)
os.wait()
os.wait()
