#!/usr/bin/env python3
"""Superseded startup_failure runs must not block a legacy merge."""

import importlib.util
from pathlib import Path
import unittest


MODULE_PATH = Path(__file__).with_name("legacy-ci-gate.py")
SPEC = importlib.util.spec_from_file_location("legacy_ci_gate", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)

HEAD = "d0740f7bca8255f0f68eda5e61d40685ad2d414f"


def make_run(run_id, name="Design gate", status="completed",
             conclusion="success", created_at="2026-12-03T12:00:00Z"):
    run = {"id": run_id, "name": name, "status": status,
           "conclusion": conclusion, "head_sha": HEAD}
    if created_at is not None:
        run["created_at"] = created_at
    return run


def with_tests(*runs):
    return [make_run(1, name="Tests", created_at="2026-12-03T12:00:00Z"), *runs]


class SupersededStartupFailureTests(unittest.TestCase):
    def test_superseded_startup_failure_passes(self):
        runs = with_tests(
            make_run(10, conclusion="startup_failure",
                     created_at="2026-12-03T10:00:00Z"),
            make_run(11, conclusion="startup_failure",
                     created_at="2026-12-03T10:05:00Z"),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        self.assertEqual(gate.refusals(runs, HEAD), [])

    def test_startup_failure_with_only_older_success_refuses(self):
        runs = with_tests(
            make_run(12, conclusion="success",
                     created_at="2026-12-03T09:00:00Z"),
            make_run(10, conclusion="startup_failure",
                     created_at="2026-12-03T10:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_startup_failure_with_no_success_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="startup_failure",
                     created_at="2026-12-03T10:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_startup_failure_with_missing_created_at_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="startup_failure", created_at=None),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_startup_failure_with_malformed_created_at_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="startup_failure", created_at="not-a-time"),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_superseded_failure_still_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="failure",
                     created_at="2026-12-03T10:00:00Z"),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_superseded_timed_out_still_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="timed_out",
                     created_at="2026-12-03T10:00:00Z"),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)

    def test_cancelled_with_success_still_passes(self):
        runs = with_tests(
            make_run(10, conclusion="cancelled",
                     created_at="2026-12-03T10:00:00Z"),
            make_run(12, conclusion="success",
                     created_at="2026-12-03T11:00:00Z"),
        )
        self.assertEqual(gate.refusals(runs, HEAD), [])

    def test_cancelled_without_success_still_refuses(self):
        runs = with_tests(
            make_run(10, conclusion="cancelled",
                     created_at="2026-12-03T10:00:00Z"),
        )
        problems = gate.refusals(runs, HEAD)
        self.assertTrue(any("10" in problem for problem in problems), problems)


if __name__ == "__main__":
    unittest.main()
