"""Offline checks for the shipped background scan test and its release wiring."""

import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
PARSE = runpy.run_path(str(ROOT / "scripts/lib/workflow-gates.py"))["parse_workflow"]
SCAN = runpy.run_path(str(ROOT / "scripts/check-background-scans.py"))
ACTION = "./.github/actions/check-background-scans"


class BackgroundScanTests(unittest.TestCase):
    def test_release_checks_shipped_binaries_only_where_ocr_works_on_the_runner(self):
        jobs = PARSE(ROOT / ".github/workflows/release.yml")["jobs"]
        calls = {
            name: (index, step) for name, job in jobs.items()
            for index, step in enumerate(job.get("steps", [])) if step.get("uses") == ACTION
        }
        self.assertEqual(set(calls), {"e2e-win32-x64", "e2e-linux-x64", "e2e-linux-arm64-scans"})
        for name, path in {
            "e2e-win32-x64": "target/x86_64-pc-windows-msvc/release/aft.exe",
            "e2e-linux-x64": "target/x86_64-unknown-linux-gnu/release/aft",
        }.items():
            steps = jobs[name]["steps"]
            index, step = calls[name]
            self.assertEqual(step["with"]["program"], path)
            self.assertFalse(step.get("continue-on-error"))
            names = [entry.get("name") for entry in steps]
            self.assertLess(names.index("Verify shipped binary provenance"), index)
            self.assertLess(index, names.index("Verify tested bytes are unchanged"))
        arm = jobs["e2e-linux-arm64-scans"]
        self.assertEqual(arm["needs"], "build-linux-arm64")
        self.assertEqual(arm["runs-on"], "ubuntu-24.04-arm")
        index, step = calls["e2e-linux-arm64-scans"]
        downloaded = arm["steps"][index - 2]["with"]
        self.assertEqual(downloaded["name"], "linux-arm64")
        self.assertEqual(step["with"]["program"], f"{downloaded['path']}/aft")
        self.assertFalse(step.get("continue-on-error"))

    def test_grep_wins_without_any_foreground_open(self):
        replies = [
            {"id": "configure", "success": True},
            {"id": "grep", "success": True, "text": "8732 2436 7352 1254 3107"},
            {"id": "grep", "success": True, "matches": [
                {"place": f"page {page}, scan", "match_text": number}
                for page, number in enumerate("8732 2436 7352 1254 3107".split(), 1)
            ]},
        ]
        aft = SimpleNamespace(stdin=io.StringIO(), stdout=map(json.dumps, replies))
        with patch("time.sleep"):
            self.assertTrue(SCAN["check"](aft, ROOT, ROOT))
        sent = list(map(json.loads, aft.stdin.getvalue().splitlines()))
        self.assertEqual([frame["command"] for frame in sent], ["configure", "grep", "grep"])

    def test_a_reader_that_ends_late_is_waited_for_and_one_that_stays_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp) / "check"
            folder.mkdir()
            real, held = shutil.rmtree, [PermissionError("in use"), PermissionError("in use")]

            def rmtree(path):
                if held:
                    raise held.pop()
                real(path)

            with patch("shutil.rmtree", rmtree), patch("time.sleep"):
                SCAN["remove"](folder)
            self.assertFalse(folder.exists())
            folder.mkdir()
            with patch("shutil.rmtree", side_effect=PermissionError("in use")), patch("time.sleep"):
                with self.assertRaisesRegex(SystemExit, "still uses the check's folder 0 seconds after"):
                    SCAN["remove"](folder, 0)

    def test_only_a_confirmed_and_unrecovered_download_failure_is_retryable(self):
        network = "ONNX Runtime install failed error=ONNX Runtime HTTP request failed"
        setup = "ONNX Runtime install failed error=Permission denied"
        model = "The scan-reading model download failed"
        reader = "The document reader failed while drawing a scanned page"
        failed = SCAN["download_failed"]
        self.assertTrue(failed(network))
        self.assertTrue(failed(model))
        self.assertFalse(failed(setup))
        self.assertFalse(failed(f"{network}\nONNX Runtime installed"))
        self.assertFalse(failed(f"{model}\nThe scan-reading model download finished"))
        self.assertFalse(failed(f"{reader}\n{model}"))

    @unittest.skipUnless(shutil.which("bash"), "requires bash to exercise the action")
    def test_retry_action_preserves_non_download_failures_and_stops_after_three_attempts(self):
        action = PARSE(ROOT / ACTION / "action.yml")["runs"]["steps"][0]["run"]
        stub = """
python3() {
  printf 'scan (%s)\\n' "$2"
  local result="${RESULTS%% *}"
  RESULTS="${RESULTS#* }"
  return "$result"
}
"""
        for statuses, result, calls in [("75 75 75", 75, 3), ("75 0", 0, 2), ("1 0", 1, 1)]:
            with self.subTest(statuses=statuses):
                process = subprocess.run(
                    ["bash", "-e", "-c", stub + action],
                    env=dict(os.environ, RUNNER_OS="Linux", RESULTS=statuses,
                             AFT_SCAN_CHECK_PROGRAM="path with spaces/aft"),
                    text=True, capture_output=True, timeout=5,
                )
                self.assertEqual(process.returncode, result, process.stderr)
                self.assertEqual(process.stdout.count("scan (path with spaces/aft)"), calls)
