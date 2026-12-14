"""Finite-lived children in separate groups; no test-side signals needed."""

import os
from pathlib import Path
import sys
import time

directory = Path(sys.argv[1])
(directory / "root.pid").write_text(str(os.getpid()))
(directory / "parent.pgid").write_text(str(os.getpgrp()))
for name in ("first", "second"):
    if os.fork() != 0:
        continue
    os.setpgid(0, 0)
    (directory / (name + ".pgid")).write_text(str(os.getpgrp()))
    for fd in (0, 1, 2):
        os.close(fd)
    (directory / (name + ".pid.new")).write_text(str(os.getpid()))
    (directory / (name + ".pid.new")).rename(directory / (name + ".pid"))
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if (directory / "after-reply").exists():
            (directory / (name + ".alive")).touch()
            break
        time.sleep(0.025)
    os._exit(0)
if sys.argv[2] == "detach":
    deadline = time.monotonic() + 1
    while time.monotonic() < deadline:
        if all((directory / (name + ".pid")).exists() for name in ("first", "second")):
            sys.exit(0)
        time.sleep(0.01)
    sys.exit(1)
os.wait()
os.wait()
