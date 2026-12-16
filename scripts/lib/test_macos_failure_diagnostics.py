"""Exercise macOS failure-log filtering without querying a host log."""

import importlib.util
import io
import unittest
from pathlib import Path
from unittest.mock import Mock

SCRIPT = Path(__file__).resolve().parents[1] / "macos-failure-diagnostics.py"
SPEC = importlib.util.spec_from_file_location("macos_failure_diagnostics", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
diagnostics = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(diagnostics)


def event(message):
    return b"2026-12-16 21:06:32.107 Df kernel[0:867] " + message + b"\n"


class MacOSFailureDiagnosticsTests(unittest.TestCase):
    def test_extracts_only_marker_and_test_pids_even_when_spawn_failed(self):
        path = Mock()
        path.open.return_value = io.BytesIO(
            b"some test pid=5000\n"
            b"  marker child iteration 15: /usr/bin/true pid=4242 test_pid=4200 unix_ms=1765925000000: killed by SIGKILL\n"
            b"  marker child iteration 0: /usr/bin/true test_pid=1300 unix_ms=1765926000000: spawn failed\n"
        )
        self.assertEqual(diagnostics.marker_pids(path), {b"4242", b"4200", b"1300"})

    def test_matches_pid_tokens_only_on_relevant_lines(self):
        code_sign = event(b"CODE SIGNING: process 4242[true]: invalid page")
        jetsam = event(b"memorystatus: killing process 14242")
        sandbox = event(b"Sandbox: aft-shell(4200) deny(1) file-read-data")
        other_event = event(b"pid=4242 routine hardware activity")
        recent, related = diagnostics.collect(
            [code_sign, jetsam, sandbox, other_event], {b"4242", b"4200"}
        )
        self.assertEqual(list(recent), [code_sign, jetsam, sandbox])
        self.assertEqual(list(related), [code_sign, sandbox])

    def test_preserves_pid_line_when_recent_excerpt_rolls_over(self):
        kill = event(b"process 4242 killed")
        large_line = event(b"Sandbox: " + b"x" * (diagnostics.MAX_LINE_BYTES * 2))
        recent, related = diagnostics.collect(
            [kill] + [large_line] * (diagnostics.MAX_RECENT_LINES + 1), {b"4242"}
        )
        self.assertEqual(len(recent), diagnostics.MAX_RECENT_LINES)
        self.assertEqual(list(related), [kill])
        self.assertNotIn(kill, recent)
        self.assertTrue(all(len(line) <= diagnostics.MAX_LINE_BYTES + 1 for line in recent))

    def test_queries_around_recorded_failure_times(self):
        path = Mock()
        path.open.return_value = io.BytesIO(
            b"  marker child iteration 15: /usr/bin/true pid=4242 test_pid=4200 unix_ms=1765925000000: killed by SIGKILL\n"
            b"  marker child iteration 16: /usr/bin/true pid=4243 test_pid=4200 unix_ms=1765925060000: killed by SIGKILL\n"
        )
        pids, times = diagnostics.marker_failures(path)
        self.assertEqual(times, [1765925000000, 1765925060000])
        window, described = diagnostics.log_window(times)
        self.assertEqual(window[0], "--start")
        self.assertEqual(window[2], "--end")
        start = diagnostics.datetime.strptime(window[1], "%Y-%m-%d %H:%M:%S").timestamp()
        end = diagnostics.datetime.strptime(window[3], "%Y-%m-%d %H:%M:%S").timestamp()
        self.assertEqual(start, 1765925000 - diagnostics.WINDOW_MARGIN_S)
        self.assertEqual(end, 1765925060 + diagnostics.WINDOW_MARGIN_S)
        self.assertIn("around the recorded failures", described)

    def test_falls_back_to_recent_window_without_failure_times(self):
        self.assertEqual(diagnostics.log_window([])[0], ["--last", "20m"])
