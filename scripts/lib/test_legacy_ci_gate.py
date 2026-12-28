#!/usr/bin/env python3
"""Which workflow runs of a pull request's head block a legacy merge."""

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import sys
import unittest
import unittest.mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import train_result  # noqa: E402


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


class PackageRunTests(unittest.TestCase):
    """A package run says nothing about the merge while it is still going."""

    @staticmethod
    def package_run(event="workflow_dispatch", path=".github/workflows/release.yml", **result):
        return make_run(20, name="Release", **result) | {"event": event, "path": path}

    def test_an_unfinished_package_run_started_by_hand_holds_nothing_up(self):
        for status in sorted(gate.UNFINISHED):
            pending = []
            run = self.package_run(status=status, conclusion=None)
            self.assertEqual(gate.refusals(with_tests(run), HEAD, pending=pending), [], status)
            self.assertEqual(pending, [], status)

    def test_a_failed_package_run_and_every_other_unfinished_run_still_count(self):
        unfinished = {"status": "in_progress", "conclusion": None}
        for run in (self.package_run(conclusion="failure"), self.package_run(conclusion="cancelled"),
                    self.package_run(event="push", **unfinished),
                    self.package_run(path=".github/workflows/tests.yml", **unfinished)):
            self.assertEqual(len(gate.refusals(with_tests(run), HEAD)), 1, run)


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


class CancelledAdvisoryTests(unittest.TestCase):
    """The train script cancels Rust PR advisory for the heads that its train tests."""

    def admit(self, *runs, train=None, repo="cortexkit/aft"):
        def containing(head, asked_repo, checks, say):
            self.asked.append((head, asked_repo, "Unit / Unit tests (Linux)" in checks))
            if isinstance(train, Exception):
                raise train
            return train

        self.asked = []
        listed = with_tests(*runs)
        output = io.StringIO()
        with unittest.mock.patch.object(train_result, "containing", containing), \
                unittest.mock.patch.object(sys, "stdin", io.StringIO(json.dumps(
                    [{"total_count": len(listed), "workflow_runs": listed}]))), \
                contextlib.redirect_stderr(output):
            status = gate.main(HEAD, repo=repo)
        return status, output.getvalue()

    def advisory(self, conclusion="cancelled", path=gate.ADVISORY, **fields):
        return {**make_run(20, name="Rust PR advisory", conclusion=conclusion), "path": path, **fields}

    def test_a_green_train_with_this_head_stands_in_for_the_cancelled_run(self):
        train = {"html_url": "https://example.test/17", "head_branch": "train/post1"}
        status, output = self.admit(self.advisory(), train=train)
        self.assertEqual(status, 0, output)
        self.assertEqual(self.asked, [(HEAD, "cortexkit/aft", True)])
        self.assertIn("https://example.test/17 of train/post1", output)

    def test_without_such_a_train_the_cancelled_run_refuses(self):
        for train in (None, train_result.Unclear("HTTP 502")):
            with self.subTest(train=train):
                status, output = self.admit(self.advisory(), train=train)
                self.assertEqual(status, 1)
                self.assertIn("'Rust PR advisory' run 20", output)

    def test_a_train_excuses_no_other_result_and_no_other_workflow(self):
        train = {"html_url": "https://example.test/17", "head_branch": "train/post1"}
        for run in (self.advisory("failure"), self.advisory("timed_out"),
                    self.advisory(path=".github/workflows/windows-mxc-backend.yml"),
                    self.advisory(None, status="in_progress")):
            with self.subTest(run=run):
                self.assertEqual(self.admit(run, train=train)[0], 1)
                self.assertEqual(self.asked, [], "a train was asked for although nothing depends on it")


if __name__ == "__main__":
    unittest.main()
