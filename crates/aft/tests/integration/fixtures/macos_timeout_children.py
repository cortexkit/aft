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
    (directory / (name + ".pid")).write_text(str(os.getpid()))
    for fd in (0, 1, 2):
        os.close(fd)
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if (directory / "after-reply").exists():
            (directory / (name + ".alive")).touch()
            break
        time.sleep(0.025)
    os._exit(0)
os.wait()
os.wait()
