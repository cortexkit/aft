#!/usr/bin/env python3
"""Tests of scripts/ci-run-parallel.py."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "ci-run-parallel.py"


def run(*commands: str, jobs: int = 4) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(SCRIPT), "--jobs", str(jobs)], input="\n".join(commands),
                          capture_output=True, text=True, timeout=60)


class RunParallelTests(unittest.TestCase):
    def test_every_command_runs_and_one_failure_fails_the_step(self):
        with tempfile.TemporaryDirectory() as folder:
            result = run("echo first; exit 3", f"echo second; touch {folder}/ran", "", jobs=1)
            self.assertTrue((Path(folder) / "ran").exists(), "a failure must not stop the later commands")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("FAILED with status 3 after 0 s: echo first; exit 3\nfirst\n", result.stdout)
        self.assertIn("1 of 2 commands passed", result.stdout)
        self.assertIn("::error::Failed: echo first; exit 3", result.stdout)

    def test_success(self):
        result = run("echo one", "echo two >&2")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("2 of 2 commands passed", result.stdout)
        self.assertIn("two", result.stdout)

    def test_commands_overlap(self):
        # Each command waits for the other's file, so one at a time would hang.
        with tempfile.TemporaryDirectory() as folder:
            wait = "touch {0}/{1}; for _ in $(seq 100); do [ -e {0}/{2} ] && exit 0; sleep 0.1; done; exit 1"
            result = run(wait.format(folder, "a", "b"), wait.format(folder, "b", "a"), jobs=2)
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_a_failure_in_the_middle_of_a_pipe_counts_and_input_is_empty(self):
        self.assertEqual(run("false | cat").returncode, 1)
        self.assertEqual(run("[ -z \"$(cat)\" ]", "true").returncode, 0)

    def test_an_empty_list_is_an_error(self):
        self.assertEqual(run("").returncode, 2)


if __name__ == "__main__":
    unittest.main()
