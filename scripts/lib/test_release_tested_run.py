#!/usr/bin/env python3
"""A release publishes the files of exactly one successful manual run on its own source."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/release-tested-run.py"
REPO = "cortexkit/aft"
TAG = "v1.2.3"

# Answers the questions the script asks. The replies have the shape that
# GitHub's API gives, shortened to the fields around the ones that are read.
FAKE_GH = r'''
import json, os, pathlib, re, sys
args = sys.argv[1:]
root = pathlib.Path(os.environ["FAKE_GH"])
state = json.loads((root / "state.json").read_text())
with (root / "calls").open("a") as calls:
    calls.write(json.dumps(args) + "\n")
if args[:3] == ["api", "--paginate", "--slurp"]:
    path = args[3]
    if path == "repos/cortexkit/aft/actions/workflows/release.yml/runs?event=workflow_dispatch&per_page=100":
        # Two pages, so a script that reads only the first one is caught.
        runs = state["runs"]
        print(json.dumps([{"total_count": len(runs), "workflow_runs": runs[:1]}, {"total_count": len(runs), "workflow_runs": runs[1:]}]))
        sys.exit()
    run = re.fullmatch(r"repos/cortexkit/aft/actions/runs/(\d+)/artifacts\?per_page=100", path)
    if run:
        print(json.dumps([{"total_count": 1, "artifacts": state["artifacts"][run[1]]}]))
        sys.exit()
    run = re.fullmatch(r"repos/cortexkit/aft/actions/runs/(\d+)/jobs\?filter=all&per_page=100", path)
    if run:
        jobs = state["jobs"][run[1]]
        print(json.dumps([{"jobs": jobs[:1]}, {"jobs": jobs[1:]}]))
        sys.exit()
elif args[:2] == ["run", "download"]:
    value = lambda option: args[args.index(option) + 1]
    assert value("--repo") == "cortexkit/aft" and value("--name") == "installer-assets"
    manifest = {"requires_core": "0.25.37", "binaries": {"ck-aft": {"reports": state["reports"][args[2]]}}}
    pathlib.Path(value("--dir"), "release-manifest.json").write_text(json.dumps(manifest))
    sys.exit()
sys.exit(f"unexpected gh call: {args}")
'''


class TestedRunTests(unittest.TestCase):
    def setUp(self) -> None:
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="tested-run-", dir=scratch)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        (self.root / "bin").mkdir()
        gh = self.root / "bin/gh"
        gh.write_text(f"#!{sys.executable}\n{FAKE_GH}")
        gh.chmod(0o755)
        self.env = {key: value for key, value in os.environ.items() if not key.startswith(("GIT_", "GITHUB_"))}
        self.env.update(FAKE_GH=str(self.root), PATH=f"{self.root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                        GITHUB_REPOSITORY=REPO, GITHUB_OUTPUT=str(self.root / "output"), HOME=str(self.root))
        self.git("init", "-qb", "main")
        for key, value in (("user.name", "Fixture"), ("user.email", "fixture@example.invalid"),
                           ("commit.gpgsign", "false"), ("core.hooksPath", "/dev/null")):
            self.git("config", key, value)
        self.base = self.commit("base")
        # The usual release: the branch was tested, then a merge commit took it to main.
        self.git("checkout", "-qb", "land/release")
        self.tested = self.commit("release")
        self.git("checkout", "-q", "main")
        self.git("merge", "-q", "--no-ff", "-m", "Merge the release", "land/release")
        self.merge = self.git("rev-parse", "HEAD")
        self.assertNotEqual(self.merge, self.tested)
        self.state: dict = {"runs": [], "artifacts": {}, "reports": {}, "jobs": {}}

    def git(self, *args: str) -> str:
        return subprocess.check_output(["git", *args], cwd=self.repo, env=self.env, text=True).strip()

    def commit(self, name: str) -> str:
        (self.repo / name).parent.mkdir(parents=True, exist_ok=True)
        (self.repo / name).write_text(name)
        self.git("add", ".")
        self.git("commit", "-qm", name)
        return self.git("rev-parse", "HEAD")

    def add_run(self, number: int, commit: str | None = None, *, reports: str = "aft 1.2.3", **changes: object) -> dict:
        commit = commit or self.tested
        run = {
            "id": number, "name": "Release", "path": ".github/workflows/release.yml", "event": "workflow_dispatch",
            "head_branch": "land/release", "head_sha": commit, "status": "completed", "conclusion": "success",
            "run_attempt": 1, "html_url": f"https://github.com/{REPO}/actions/runs/{number}",
            "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO}, **changes,
        }
        names = ["installer-assets", "linux-arm64-debug", "linux-x64-debug",
                 "windows-arm64-pdb", "windows-x64-pdb", f"shipped-linux-x64-{commit}"]
        names += [f"{name}-{commit}" for name in
                  ("tested-darwin-arm64", "signed-darwin-x64", "tested-win32-x64", "tested-linux-x64")]
        self.state["runs"].append(run)
        self.state["artifacts"][str(number)] = [
            {"id": number * 100 + index, "name": name, "expired": False} for index, name in enumerate(names)]
        self.state["reports"][str(number)] = reports
        steps = ["Download shipped program", "Run shipped E2E suite", "Verify tested bytes are unchanged",
                 "Upload tested program"]
        upgrade = ["Download tested program", "Verify and unpack the publishing binary",
                   "Download the previous public installer", "Check upgrade and rollback over the previous installation"]
        matrix = {
            "Shipped E2E (Linux x64)": steps + ["Verify shipped binary provenance"],
            "Shipped E2E (Windows x64)": steps + ["Verify shipped binary provenance"],
            "Shipped E2E (macOS ARM64)": steps + ["Verify signed binary provenance",
                "Verify signature and warm tested binary", "Verify hardened ONNX and Pulley loads"],
            **{f"Step from public release ({platform})": upgrade
               for platform in ("linux-x64", "darwin-arm64", "windows-x64")},
            "Build installer assets": ["Package alpha distribution zips", "Assemble and verify installer release assets",
                                       "Upload installer assets"],
            "Rehearse release packaging": ["Set an unpublished rehearsal version", "Rehearse crates.io publishing",
                                           "Materialize crate archives for inspection", "Check packaged crate sizes",
                                           "Audit Linux glibc floor"],
        }
        self.state["jobs"][str(number)] = [
            {"id": index, "name": name, "status": "completed", "conclusion": "success", "steps": [
                {"name": step, "status": "completed", "conclusion": "success"} for step in required]}
            for index, (name, required) in enumerate(matrix.items(), 1)
        ]
        return run

    def ask(self, commit: str | None = None, **env: str) -> subprocess.CompletedProcess:
        (self.root / "state.json").write_text(json.dumps(self.state))
        (self.root / "output").unlink(missing_ok=True)
        return subprocess.run([sys.executable, str(SCRIPT), "--commit", commit or self.merge, "--tag", TAG],
                              cwd=self.repo, env={**self.env, **env}, capture_output=True, text=True)

    def assert_found(self, result: subprocess.CompletedProcess, number: int, commit: str) -> None:
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, f"run_id={number}\ncommit={commit}\n")
        self.assertEqual((self.root / "output").read_text(), result.stdout)

    def assert_refused(self, result: subprocess.CompletedProcess, *reasons: str) -> None:
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        for reason in reasons:
            self.assertIn(reason, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertFalse((self.root / "output").exists())

    def test_the_run_before_the_merge_is_found_from_the_merge_commit(self) -> None:
        self.add_run(1, self.base)
        self.add_run(2)
        self.assert_found(self.ask(), 2, self.tested)

    def test_a_run_on_the_released_commit_itself_counts(self) -> None:
        self.add_run(3, self.merge)
        self.assert_found(self.ask(), 3, self.merge)

    def test_other_files_or_an_unrelated_commit_with_the_same_files_do_not_count(self) -> None:
        self.add_run(1)
        later = self.commit("one more change")
        self.assert_refused(self.ask(later), f"no manual run of release.yml was made on the source of {later}",
                            "has other files or isn't in this commit's history", "gh workflow run release.yml --ref <branch>")
        self.git("checkout", "-q", "--orphan", "copy", self.merge)
        self.git("commit", "-qm", "same files, no common history")
        self.state["runs"].clear()
        self.add_run(2, self.git("rev-parse", "HEAD"))
        self.assert_refused(self.ask(), "no manual run of release.yml was made")
        self.state["runs"].clear()
        self.add_run(3, "f" * 40)
        self.assert_refused(self.ask(), "no manual run of release.yml was made")

    def test_a_fix_in_a_file_that_only_checks_publishing_needs_no_new_build(self) -> None:
        self.add_run(1)
        self.commit("scripts/lib/test_native_release_workflow.py")
        self.commit("benchmarks/aft-search/slice-descriptors/fix.json")
        fixed = self.commit("docs/governed-publication.md")
        self.assert_found(self.ask(fixed), 1, self.tested)
        # One other file beside them, or a renamed one, and the build is another.
        for name in ("scripts/publish-crates.sh", "scripts/lib/test_native_release_workflow.py.bak", "benchmarks/aft-search/slice-descriptors.json"):
            with self.subTest(name=name):
                self.git("checkout", "-q", "--detach", fixed)
                self.assert_refused(self.ask(self.commit(name)), "no manual run of release.yml was made")
        self.git("checkout", "-q", "--detach", fixed)
        self.git("mv", "release", "scripts/release-tested-run.py")
        self.git("commit", "-qm", "rename")
        self.assert_refused(self.ask(self.git("rev-parse", "HEAD")), "no manual run of release.yml was made")

    def test_two_runs_of_the_source_are_both_named(self) -> None:
        self.add_run(1)
        self.add_run(2, self.merge)
        self.assert_refused(self.ask(), "2 runs built the source", "actions/runs/1", "actions/runs/2", "Delete the runs that weren't")

    def test_changes_to_mac_app_packaging_require_a_new_tested_run(self) -> None:
        self.add_run(1)
        # Both tested apps go through installer-assets. A run from before a
        # packaging change cannot supply that artifact to the new workflow.
        for name in (".github/workflows/release.yml", ".github/actions/macos-app/action.yml",
                     "scripts/release-macos-app.sh", "scripts/release-installer-assets.py"):
            with self.subTest(path=name):
                self.git("checkout", "-q", "--detach", self.merge)
                self.assert_refused(self.ask(self.commit(name)), "no manual run of release.yml was made")

    def test_runs_that_cannot_be_published_are_refused_with_their_reason(self) -> None:
        fork = {"full_name": "someone/aft"}
        for changes, reason in (
            ({"conclusion": "failure"}, "it ended with failure"),
            ({"conclusion": "cancelled"}, "it ended with cancelled"),
            ({"status": "in_progress", "conclusion": None}, "it hasn't finished yet (in_progress)"),
            ({"path": ".github/workflows/tests.yml"}, "it ran .github/workflows/tests.yml, not release.yml"),
            ({"event": "schedule"}, "it was started by schedule, not by hand"),
            ({"head_repository": fork}, "it belongs to someone/aft, not to cortexkit/aft"),
            ({"repository": fork}, "it belongs to someone/aft, not to cortexkit/aft"),
            ({"head_repository": None}, "it belongs to a deleted repository"),
        ):
            with self.subTest(changes=changes):
                self.state["runs"].clear()
                self.add_run(1, **changes)
                self.assert_refused(self.ask(), "run 1 (", reason, "gh workflow run release.yml")
                # Beside a good run, the bad one is no second candidate.
                self.add_run(2, self.merge)
                self.assert_found(self.ask(), 2, self.merge)

    def test_every_file_that_publishing_needs_must_still_be_there(self) -> None:
        self.add_run(1)
        artifacts = self.state["artifacts"]["1"]
        needed = [artifact for artifact in artifacts if not artifact["name"].startswith("shipped-")]
        self.assertEqual(len(needed), 9)
        for artifact in needed:
            with self.subTest(artifact=artifact["name"]):
                artifact["expired"] = True
                self.assert_refused(self.ask(), f"GitHub has deleted its expired files: {artifact['name']}")
                # A rerun of the job uploaded the file again.
                artifacts.append({**artifact, "id": 999, "expired": False})
                self.assert_found(self.ask(), 1, self.tested)
                artifacts.pop()
                artifacts.remove(artifact)
                self.assert_refused(self.ask(), f"it has no {artifact['name']}")
                artifact["expired"] = False
                artifacts.append(artifact)
        self.assert_found(self.ask(), 1, self.tested)

    def test_a_rehearsal_of_publishing_is_no_candidate(self) -> None:
        self.add_run(1)
        self.add_run(2, self.merge)
        self.state["artifacts"]["2"] = [{"id": 1, "name": "rehearsal-report", "expired": False}]
        self.assert_found(self.ask(), 1, self.tested)
        # The run that asks isn't reported as an unfinished build of the source.
        self.state["runs"].clear()
        self.add_run(7, self.merge, status="in_progress", conclusion=None)
        result = self.ask(GITHUB_RUN_ID="7")
        self.assert_refused(result, "no manual run of release.yml was made")
        self.assertNotIn("run 7", result.stderr)

    def test_requires_a_green_compatibility_job_for_each_shipped_platform(self) -> None:
        run = self.add_run(1)
        jobs = self.state["jobs"]["1"]
        windows = next(job for job in jobs if job["name"] == "Step from public release (windows-x64)")
        jobs.remove(windows)
        self.assert_refused(self.ask(), "Step from public release (windows-x64): missing")
        jobs.append(windows)
        run["conclusion"] = "failure"
        jobs.insert(0, {**windows, "id": 7, "conclusion": "failure"})
        self.assert_refused(self.ask(), "Step from public release (windows-x64): failure")
        run["conclusion"] = "success"
        jobs.append({**windows, "id": 8})
        self.assert_found(self.ask(), 1, self.tested)

    def test_artifacts_cannot_hide_missing_skipped_or_failed_release_steps(self) -> None:
        self.add_run(1)
        jobs = self.state["jobs"]["1"]
        for job_name, step_name in (
            ("Shipped E2E (macOS ARM64)", "Verify hardened ONNX and Pulley loads"),
            ("Shipped E2E (Windows x64)", "Run shipped E2E suite"),
            ("Shipped E2E (Linux x64)", "Verify tested bytes are unchanged"),
            ("Step from public release (linux-x64)", "Check upgrade and rollback over the previous installation"),
            ("Step from public release (darwin-arm64)", "Verify and unpack the publishing binary"),
            ("Step from public release (windows-x64)", "Download the previous public installer"),
            ("Build installer assets", "Assemble and verify installer release assets"),
            ("Rehearse release packaging", "Rehearse crates.io publishing"),
        ):
            job = next(job for job in jobs if job["name"] == job_name)
            original = job["steps"].copy()
            for outcome in ("missing", "skipped", "failure"):
                with self.subTest(job=job_name, step=step_name, outcome=outcome):
                    job["steps"] = [step for step in original if step["name"] != step_name]
                    if outcome != "missing":
                        job["steps"].append({"name": step_name, "status": "completed", "conclusion": outcome})
                    self.assert_refused(self.ask(), f"{job_name} / {step_name}: {outcome}")
            job["steps"] = original

    def test_a_shipped_job_cannot_be_skipped_even_with_a_tested_artifact(self) -> None:
        self.add_run(1)
        jobs = self.state["jobs"]["1"]
        linux = jobs.pop(0)
        self.assert_refused(self.ask(), "Shipped E2E (Linux x64): missing")
        jobs.append(linux)
        for outcome in ("skipped", "failure"):
            with self.subTest(outcome=outcome):
                linux["conclusion"] = outcome
                self.assert_refused(self.ask(), f"Shipped E2E (Linux x64): {outcome}")

    def test_the_program_must_report_the_tagged_version(self) -> None:
        self.add_run(1, reports="aft 1.2.2")
        self.assert_refused(self.ask(), "run 1 (", "isn't a build of v1.2.3", "reports 'aft 1.2.2', expected 'aft 1.2.3'")

    def test_an_unreadable_answer_or_unknown_commit_stops_the_release(self) -> None:
        self.assert_refused(self.ask("0" * 40), "this checkout has no commit")
        self.add_run(1)
        del self.state["runs"][0]["path"]
        self.assert_refused(self.ask(), "could not read the runs")


if __name__ == "__main__":
    unittest.main()
