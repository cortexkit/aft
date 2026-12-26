#!/usr/bin/env python3
"""Tests of scripts/lib/train_result.py with an in-memory GitHub."""

from datetime import datetime, timedelta, timezone
import hashlib
import json
from pathlib import Path
import sys
import unittest
from urllib.parse import parse_qs

sys.path.insert(0, str(Path(__file__).resolve().parent))
import train_result  # noqa: E402


REPO = "cortexkit/aft"
NOW = datetime(2026, 12, 25, 12, tzinfo=timezone.utc)
CHECKS = ["Landing policy", "Unit / Unit tests (Linux)"]
DESCRIPTOR = "benchmarks/aft-search/slice-descriptors/train-post1.json"
FILES = {"Cargo.lock": "lock", "crates/aft/src/lib.rs": "code",
         "benchmarks/aft-search/B1.md": "spec",
         "benchmarks/aft-search/slice-descriptors/batch-1.json": "batch"}


class GitHub:
    """Answers the endpoints that train_result asks, from commits given as {path: content}."""

    def __init__(self):
        self.commits, self.trees, self.runs, self.jobs = {}, {}, [], {}
        self.held = {}
        self.asked = []

    def commit(self, name: str, files: dict[str, str]) -> str:
        self.commits[name] = self.tree(files)
        return name

    def tree(self, files: dict[str, str]) -> str:
        entries, folders = [], {}
        for path, content in sorted(files.items()):
            head, _, rest = path.partition("/")
            if rest:
                folders.setdefault(head, {})[rest] = content
            else:
                mode, _, text = content.rpartition("|")
                entries.append({"path": head, "mode": mode or "100644", "type": "blob", "sha": f"blob-{text}"})
        entries += [{"path": name, "mode": "040000", "type": "tree", "sha": self.tree(inner)}
                    for name, inner in folders.items()]
        sha = hashlib.sha1(json.dumps(entries).encode()).hexdigest()
        self.trees[sha] = {"tree": entries, "truncated": False}
        return sha

    def run(self, run_id: int, commit: str, branch="train/post1", jobs=None, **fields) -> None:
        self.runs.append({"id": run_id, "head_sha": commit, "head_branch": branch, "event": "push",
                          "status": "completed", "conclusion": "success", "path": train_result.WORKFLOW,
                          "head_repository": {"full_name": REPO}, "html_url": f"https://example.test/{run_id}",
                          "updated_at": "2026-12-25T11:00:00Z", **fields})
        self.jobs[run_id] = jobs or [{"name": name, "conclusion": "success"} for name in CHECKS]

    def __call__(self, endpoint: str) -> dict:
        self.asked.append(endpoint)
        path = endpoint.removeprefix(f"repos/{REPO}/")
        if path.startswith("git/commits/"):
            return {"tree": {"sha": self.commits[path.split("/")[-1]]}}
        if path.startswith("compare/"):
            head, train = path.split("?")[0].removeprefix("compare/").split("...")
            held = head in self.held.get(train, ())
            return {"behind_by": 0 if held else 3, "merge_base_commit": {"sha": head if held else "base"}}
        if path.startswith("git/trees/"):
            return self.trees[path.split("/")[-1]]
        if path.startswith("actions/workflows/tests.yml/runs?"):
            query = parse_qs(path.partition("?")[2])
            page = int(query.get("page", ["1"])[0])
            size = int(query["per_page"][0])
            return {"workflow_runs": self.runs[(page - 1) * size:page * size]}
        run_id, page = int(path.split("/")[2]), int(path.rsplit("page=", 1)[1])
        size = train_result.JOBS_PER_PAGE
        return {"jobs": self.jobs[run_id][(page - 1) * size:page * size]}


class TrainResultTests(unittest.TestCase):
    def setUp(self):
        self.github = GitHub()
        self.github.commit("main", FILES)
        self.github.commit("train", {**FILES, DESCRIPTOR: "train"})
        self.said = []

    def find(self, **options):
        return train_result.find("main", REPO, CHECKS, api=self.github, now=NOW, say=self.said.append, **options)

    def assert_full_run(self, reason: str, **options):
        self.assertIsNone(self.find(**options))
        self.assertIn(reason, "\n".join(self.said))

    def test_a_train_with_only_its_own_descriptor_more_counts(self):
        self.github.run(1, "train")
        self.assertEqual(self.find()["id"], 1)

    def test_equal_commits_count(self):
        self.github.run(1, "main")
        self.assertEqual(self.find()["id"], 1)

    def test_any_other_difference_runs_everything(self):
        with_descriptor = {**FILES, DESCRIPTOR: "train"}
        without_lock = {path: content for path, content in with_descriptor.items() if path != "Cargo.lock"}
        for label, files, reason in (
            ("changed file", {**with_descriptor, "Cargo.lock": "other"}, "Cargo.lock"),
            ("missing file", without_lock, "Cargo.lock"),
            ("changed file in a folder", {**with_descriptor, "crates/aft/src/lib.rs": "other"}, "crates"),
            ("changed neighbour", {**with_descriptor, "benchmarks/aft-search/B1.md": "x"}, "benchmarks/aft-search/B1.md"),
            ("changed descriptor", {**with_descriptor, "benchmarks/aft-search/slice-descriptors/batch-1.json": "x"},
             "slice-descriptors/batch-1.json"),
            ("another train's descriptor",
             {**FILES, "benchmarks/aft-search/slice-descriptors/train-post2.json": "x"}, "train-post2.json"),
            ("executable bit", {**with_descriptor, "Cargo.lock": "100755|lock"}, "Cargo.lock"),
        ):
            with self.subTest(label):
                self.setUp()
                self.github.commit("train", files)
                self.github.run(1, "train")
                self.assert_full_run(reason)

    def test_the_descriptor_may_only_be_on_the_train(self):
        self.github.commit("main", {**FILES, DESCRIPTOR: "other text"})
        self.github.run(1, "train")
        self.assert_full_run("train-post1.json")

    def test_a_shortened_listing_is_unclear(self):
        self.github.run(1, "train")
        for tree in self.github.trees.values():
            tree["truncated"] = True
        with self.assertRaises(train_result.Unclear):
            self.find()

    def test_only_successful_train_pushes_of_this_repository_count(self):
        for field, value in (("event", "workflow_dispatch"), ("status", "in_progress"), ("conclusion", "failure"),
                             ("head_branch", "ci-speed/post1"), ("path", ".github/workflows/other.yml"),
                             ("head_repository", {"full_name": "someone/aft"})):
            with self.subTest(field):
                self.setUp()
                self.github.run(1, "train", **{field: value})
                self.assertIsNone(self.find())
                self.assertEqual(self.github.asked[1:], [], "a run that can't count was compared")

    def test_an_old_result_counts_only_without_an_age_limit(self):
        self.github.run(1, "train", updated_at="2026-12-24T11:59:00Z")
        self.assert_full_run("more than 24 hours ago")
        self.assertEqual(self.find(max_age=None)["id"], 1)

    def test_a_delayed_release_finds_its_train_on_the_second_page(self):
        for run_id in range(train_result.RUNS_PER_PAGE + 1, 1, -1):
            self.github.run(run_id, "main", branch="main")
        self.github.run(1, "train", updated_at="2026-12-24T11:59:00Z")
        self.assertIsNone(self.find())
        self.assertEqual(len(self.github.asked), 1)
        self.assertEqual(self.find(max_age=None), self.github.runs[-1])

    def test_every_required_check_must_have_succeeded_there(self):
        green = {"name": CHECKS[0], "conclusion": "success"}
        for label, jobs in (("missing", [green]), ("failed", [green, {"name": CHECKS[1], "conclusion": "failure"}]),
                            ("skipped", [green, {"name": CHECKS[1], "conclusion": "skipped"}]),
                            ("both", [green, {"name": CHECKS[1], "conclusion": "success"},
                                      {"name": CHECKS[1], "conclusion": "cancelled"}])):
            with self.subTest(label):
                self.setUp()
                self.github.run(1, "train", jobs=jobs)
                self.assert_full_run(f"'{CHECKS[1]}' did not succeed there")

    def test_every_page_of_jobs_is_read(self):
        others = [{"name": f"job {number}", "conclusion": "success"} for number in range(100)]
        self.github.run(1, "train", jobs=[*others, *({"name": name, "conclusion": "success"} for name in CHECKS)])
        self.assertEqual(self.find()["id"], 1)

    def test_a_train_that_holds_a_head_is_found(self):
        def find(**options):
            return train_result.containing("head", REPO, CHECKS, api=self.github, now=NOW, say=self.said.append, **options)

        self.github.run(1, "train")
        self.assertIsNone(find())
        self.assertIn("does not hold head", self.said[-1])
        self.github.held["train"] = ["head"]
        self.assertEqual(find()["id"], 1)
        self.github.jobs[1][0]["conclusion"] = "failure"
        self.assertIsNone(find())
        self.assertIn(f"'{CHECKS[0]}' did not succeed there", self.said[-1])
        self.github.runs[0].update(conclusion="failure")
        self.assertIsNone(find())

    def test_the_newest_matching_train_is_taken(self):
        self.github.commit("other", {**FILES, "Cargo.lock": "other"})
        self.github.run(1, "train")
        self.github.run(3, "other", branch="train/post3")
        self.github.run(2, "train")
        self.assertEqual(self.find()["id"], 2)

    def test_a_failed_request_means_a_full_run_and_no_red_job(self):
        def broken(endpoint):
            raise train_result.Unclear("HTTP 502")
        self.assertIsNone(train_result.find_for_main("main", REPO, api=broken, say=self.said.append))
        self.assertIn("HTTP 502", self.said[0])

    def test_the_job_summary_names_the_run_or_the_reasons(self):
        self.github.run(17, "train")
        text = train_result.summary("main", self.find(), [])
        for part in ("[Run 17](https://example.test/17)", "`train/post1`", "`train`", "`main`"):
            self.assertIn(part, text)
        text = train_result.summary("main", None, ["run 17 of train/post1: tested other files, for example crates"])
        self.assertIn("### Full test run", text)
        self.assertIn("- run 17 of train/post1: tested other files", text)

    def test_the_required_list_of_the_repository_is_readable(self):
        root = Path(__file__).resolve().parents[2]
        self.assertIn("Unit / Unit tests (Linux)", train_result.required_checks(root / train_result.REQUIRED_CHECKS))

    def test_the_descriptor_is_named_as_the_train_script_names_it(self):
        self.assertEqual(train_result.descriptor_name("train/post1225f"), "train-post1225f.json")


if __name__ == "__main__":
    unittest.main()
