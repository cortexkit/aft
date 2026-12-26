#!/usr/bin/env python3
"""Keep branch-private caches from evicting the shared main baseline."""

import importlib.util
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("workflow_gates", Path(__file__).with_name("workflow-gates.py"))
assert SPEC is not None and SPEC.loader is not None
parser = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(parser)

DEPS_SPEC = importlib.util.spec_from_file_location("ci_deps_cache", ROOT / "scripts/ci-deps-cache.py")
assert DEPS_SPEC is not None and DEPS_SPEC.loader is not None
deps = importlib.util.module_from_spec(DEPS_SPEC)
DEPS_SPEC.loader.exec_module(deps)

DEPS_RESTORE = "./.github/actions/deps-cache-restore"


def main_write_condition(file: str) -> str:
    condition = "github.ref == 'refs/heads/main'"
    if file == "tests.yml":
        return condition + " && toJSON(inputs.cache_write) != 'false'"
    if file in ("_unit-suite.yml", "_e2e-suite.yml"):
        return condition + " && inputs.cache_write"
    return condition


def steps():
    for path in sorted((ROOT / ".github/workflows").glob("*.yml")):
        workflow = parser.parse_workflow(str(path))
        for job_id, job in workflow.get("jobs", {}).items():
            for step in job.get("steps", []):
                yield path.name, job_id, workflow, job, step


class CacheWritePolicyTests(unittest.TestCase):
    def test_one_main_only_workflow_writes_the_dependency_folders(self):
        writers = set()
        for file, job_id, workflow, job, step in steps():
            if step.get("uses", "").startswith("actions/cache/save@") and step["with"]["path"] == "target":
                writers.add((file, job_id))
                # Pull requests, forks included, can never start the writer.
                self.assertEqual(set(workflow["on"]), {"push", "schedule", "workflow_dispatch"})
                self.assertEqual(workflow["on"]["push"]["branches"], ["main"])
                self.assertEqual(job["if"], "${{ github.ref == 'refs/heads/main' }}")
                # Our own crates are dropped and the predecessor deleted first.
                runs = [prior.get("run", "") for prior in job["steps"][:job["steps"].index(step)]]
                self.assertEqual(runs[-2], "python scripts/ci-deps-cache.py prune")
                self.assertTrue(runs[-1].startswith("python scripts/ci-deps-cache.py replace "))
        self.assertEqual(writers, {("dependency-cache.yml", "save")})

    def test_no_other_cache_of_compiled_code_is_configured(self):
        # A compiler cache makes one request per crate, far beyond GitHub's
        # per-minute limits, and per-job folders overflow the 10 GB store.
        for path in (ROOT / ".github").rglob("*.yml"):
            text = path.read_text(encoding="utf-8")
            with self.subTest(file=path.name):
                self.assertNotRegex(text, r"(?i)sccache|rust-cache@|RUSTC_WRAPPER")

    def test_readers_name_an_existing_folder_and_release_builds_read_none(self):
        writer = parser.parse_workflow(str(ROOT / ".github/workflows/dependency-cache.yml"))["jobs"]["save"]
        written = {row["folder"] for row in writer["strategy"]["matrix"]["include"]}
        read = set()
        for file, job_id, _, _, step in steps():
            if step.get("uses") != DEPS_RESTORE:
                continue
            with self.subTest(file=file, job=job_id):
                self.assertNotIn("release", file)
                self.assertEqual(step["name"], deps.RESTORE_STEP, "the daily check finds readers by this name")
                self.assertNotIn("if", step)
                # The literals of an expression that picks a folder, or a plain name.
                expression = step["with"]["folder"]
                folders = set(re.findall(r"(?:&&|\|\|) '([\w-]+)'", expression)) or {expression}
                self.assertLessEqual(folders, written)
                read |= folders
        self.assertEqual(read, written, "every stored folder needs a reader")
        for path in (ROOT / ".github/actions").glob("release-*/action.yml"):
            self.assertNotIn("actions/cache", path.read_text(encoding="utf-8"))

    def test_linux_folders_are_written_on_the_oldest_image_that_reads_them(self):
        writer = parser.parse_workflow(str(ROOT / ".github/workflows/dependency-cache.yml"))["jobs"]["save"]
        written = {row["os"] for row in writer["strategy"]["matrix"]["include"] if row["os"].startswith("ubuntu")}
        readers = {job["runs-on"] for _, _, _, job, step in steps()
                   if step.get("uses") == DEPS_RESTORE and str(job["runs-on"]).startswith("ubuntu-2")}
        self.assertEqual(written, {min(readers)})

    def test_action_cache_saves_only_on_main_and_keeps_restore_keys_identical(self):
        found = 0
        for file, job_id, _, job, step in steps():
            uses = step.get("uses", "")
            with self.subTest(file=file, job=job_id, action=uses):
                self.assertFalse(uses.startswith("actions/cache@"), "composite cache action saves unconditionally")
                if not uses.startswith("actions/cache/save@"):
                    continue
                found += 1
                condition = re.escape(main_write_condition(file))
                match = re.fullmatch(
                    rf"\$\{{\{{ {condition} && steps\.([\w-]+)\.outputs\.cache-hit != 'true' \}}\}}",
                    step.get("if", ""),
                )
                self.assertIsNotNone(match, "cache save must reject non-main refs and respect the soak's read-only policy")
                assert match is not None
                restore = next(s for s in job["steps"] if s.get("id") == match.group(1))
                self.assertTrue(restore["uses"].startswith("actions/cache/restore@"))
                self.assertEqual(step["with"]["path"], restore["with"]["path"])
                self.assertEqual(step["with"]["key"], "${{ steps." + match.group(1) + ".outputs.cache-primary-key }}")
                self.assertNotIn("github.ref", restore.get("if", ""))
                self.assertNotIn("cache_write", restore.get("if", ""))
                self.assertGreater(job["steps"].index(step), job["steps"].index(restore))
        self.assertGreater(found, 0)

    def test_integration_shards_restore_typescript_servers_in_read_only_runs(self):
        path = ROOT / ".github/actions/integration-shard/action.yml"
        shard_steps = parser.parse_workflow(str(path))["runs"]["steps"]
        restore = next(step for step in shard_steps if step.get("id") == "typescript-servers")
        save = next(step for step in shard_steps if step.get("uses") == "actions/cache/save@v4")
        self.assertEqual(restore["uses"], "actions/cache/restore@v4")
        self.assertNotIn("AFT_CI_CACHE_READ_ONLY", restore["if"])
        self.assertIn("env.AFT_CI_CACHE_READ_ONLY != 'true'", save["if"])
        self.assertEqual(save["with"]["key"], "${{ steps.typescript-servers.outputs.cache-primary-key }}")


if __name__ == "__main__":
    unittest.main()
