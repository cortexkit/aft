#!/usr/bin/env python3
"""Capture a bounded excerpt of the hosted macOS log after a Rust test failure."""

import re
import subprocess
import sys
from collections import deque
from datetime import datetime
from pathlib import Path

PREDICATE = (
    'sender == "kernel" OR subsystem == "com.apple.sandbox" OR process == "amfid" '
    'OR eventMessage CONTAINS "memorystatus"'
)
EVENT = re.compile(
    rb"kill|jetsam|memorystatus|code[- ]sign|codesign|invalid (?:signature|page)|sandbox",
    re.IGNORECASE,
)
MARKER_PIDS = re.compile(rb"marker child iteration \d+: /usr/bin/true (?:pid=(\d+) )?test_pid=(\d+)\b")
FAILURE_TIME = re.compile(rb"marker child iteration \d+: .*?\bunix_ms=(\d+)")
# Seconds of log kept on each side of the recorded failure times. The gate keeps
# running other tests after a failure, so a window counted back from collection
# could miss the event.
WINDOW_MARGIN_S = 120
RECENT_FALLBACK = "20m"
MAX_RECENT_LINES = 200
MAX_PID_LINES = 30
MAX_LINE_BYTES = 2048


def marker_failures(gate_log):
    """The marker/test PIDs and failure times (Unix ms) the gate log records."""
    pids = set()
    times = []
    try:
        with gate_log.open("rb") as source:
            for line in source:
                if match := MARKER_PIDS.search(line):
                    pids.update(pid for pid in match.groups() if pid)
                if match := FAILURE_TIME.search(line):
                    times.append(int(match.group(1)))
    except FileNotFoundError:
        pass  # The test gate might have failed before opening its log.
    return pids, times


def marker_pids(gate_log):
    return marker_failures(gate_log)[0]


def log_window(times):
    """`log show` arguments covering the recorded failures, or the recent fallback."""
    if not times:
        return ["--last", RECENT_FALLBACK], f"last {RECENT_FALLBACK}"

    def stamp(unix_s):
        # `log show` reads --start/--end in the host's local time.
        return datetime.fromtimestamp(unix_s).strftime("%Y-%m-%d %H:%M:%S")

    start = stamp(min(times) / 1000 - WINDOW_MARGIN_S)
    end = stamp(max(times) / 1000 + WINDOW_MARGIN_S)
    return ["--start", start, "--end", end], f"{start} to {end}, around the recorded failures"


def collect(source, pids):
    pid_pattern = (
        re.compile(rb"(?<!\d)(?:" + b"|".join(sorted(pids)) + rb")(?!\d)") if pids else None
    )
    recent = deque(maxlen=MAX_RECENT_LINES)
    related = deque(maxlen=MAX_PID_LINES)
    for line in source:
        # Compact log lines start with the date, time and severity. Search the
        # remaining text so a time component cannot be mistaken for a PID.
        fields = line.split(None, 3)
        if len(fields) != 4 or not EVENT.search(fields[3]):
            continue
        excerpt = line.rstrip(b"\r\n")[:MAX_LINE_BYTES] + b"\n"
        recent.append(excerpt)
        if pid_pattern and pid_pattern.search(fields[3]):
            related.append(excerpt)
    return recent, related


def main(gate_log, output):
    pids, times = marker_failures(gate_log)
    window, described = log_window(times)
    command = ["/usr/bin/log", "show", "--style", "compact", *window, "--predicate", PREDICATE]
    with subprocess.Popen(command, stdout=subprocess.PIPE) as log:
        recent, related = collect(log.stdout, pids)
        result = log.wait()
    with output.open("wb") as artifact:
        artifact.write(f"macOS unified log ({described}); log show exit status: {result}\n".encode())
        artifact.writelines(recent)
        if related:
            artifact.write(b"\nLines mentioning marker/test PIDs (may repeat lines above):\n")
            artifact.writelines(related)
    if result:
        print(f"macOS log show exited {result}; the diagnostic artifact may be incomplete")
    if pids:
        print(f"Marker/test PIDs: {', '.join(pid.decode() for pid in sorted(pids))}")
        if not related:
            print("No filtered macOS log lines mentioned those PIDs")
        for line in related:
            print("macOS log: " + line.decode(errors="replace").rstrip())


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
