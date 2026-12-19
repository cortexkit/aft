#!/usr/bin/env python3
"""Keep branch-private caches from evicting the shared main baseline."""

import importlib.util
from contextlib import redirect_stdout
from datetime import datetime
import io
import json
import os
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import Mock, call, patch


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("workflow_gates", Path(__file__).with_name("workflow-gates.py"))
assert SPEC is not None and SPEC.loader is not None
parser = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(parser)

PRUNE_SPEC = importlib.util.spec_from_file_location("prune_rust_cache", ROOT / "scripts/prune-rust-cache.py")
assert PRUNE_SPEC is not None and PRUNE_SPEC.loader is not None
prune = importlib.util.module_from_spec(PRUNE_SPEC)
PRUNE_SPEC.loader.exec_module(prune)

CACHE_SPEC = importlib.util.spec_from_file_location("ci_workspace_cache", ROOT / "scripts/ci-workspace-cache.py")
assert CACHE_SPEC is not None and CACHE_SPEC.loader is not None
workspace_cache = importlib.util.module_from_spec(CACHE_SPEC)
CACHE_SPEC.loader.exec_module(workspace_cache)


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
    def test_rust_cache_saves_only_on_main_without_restricting_restores(self):
        found = 0
        for file, job_id, _, _, step in steps():
            if not step.get("uses", "").startswith("Swatinem/rust-cache@"):
                continue
            found += 1
            with self.subTest(file=file, job=job_id):
                policy = step.get("with", {}).get("save-if", "")
                self.assertEqual(policy, "${{ " + main_write_condition(file) + " }}")
                self.assertNotIn("github.ref", step.get("if", ""))
                self.assertNotIn("cache_write", step.get("if", ""))
        self.assertGreater(found, 0)

    def test_workspace_targets_save_only_after_the_guard_on_writable_main_runs(self):
        restore_name = "./.github/actions/workspace-cache-restore"
        save_name = "./.github/actions/workspace-cache-save"
        restore = parser.parse_workflow(str(ROOT / restore_name / "action.yml"))["runs"]["steps"]
        save = parser.parse_workflow(str(ROOT / save_name / "action.yml"))["runs"]["steps"]
        self.assertTrue(restore[1]["uses"].startswith("actions/cache/restore@"))
        self.assertNotIn("if", restore[1])
        self.assertIn("steps.restore.outputs.cache-matched-key", restore[2]["env"]["AFT_WORKSPACE_CACHE_MATCH"])
        self.assertTrue(save[1]["uses"].startswith("actions/cache/save@"))
        write_condition = "${{ github.ref == 'refs/heads/main' && env.AFT_CI_CACHE_READ_ONLY != 'true' && inputs.hit != 'true' }}"
        self.assertEqual([step["if"] for step in save], [write_condition, write_condition])
        self.assertEqual(restore[1]["with"]["path"], save[1]["with"]["path"])
        self.assertEqual(save[1]["with"]["key"], "${{ inputs.key }}")

        outputs = parser.parse_workflow(str(ROOT / restore_name / "action.yml"))["outputs"]
        self.assertEqual(outputs["key"]["value"], restore[1]["with"]["key"])
        self.assertEqual(outputs["hit"]["value"], "${{ steps.restore.outputs.cache-hit }}")
        producers = set()
        for file, name, workflow, job, step in steps():
            if step.get("uses") != save_name:
                continue
            producers.add(name)
            self.assertEqual(file, "_unit-suite.yml")
            env = {**workflow.get("env", {}), **job.get("env", {}), **step.get("env", {})}
            self.assertEqual(env.get("AFT_CI_CACHE_READ_ONLY"), "${{ !inputs.cache_write }}")
            index = job["steps"].index(step)
            prior = job["steps"][:index]
            restored = next(s for s in prior if s.get("uses") == restore_name)
            guard = next(s for s in prior if "ci-workspace-cache.py verify " in s.get("run", ""))
            self.assertNotIn("continue-on-error", guard)
            self.assertLess(prior.index(restored), prior.index(guard))
            for output in ("key", "hit"):
                self.assertEqual(step["with"][output], f"${{{{ steps.{restored['id']}.outputs.{output} }}}}")
        self.assertEqual(producers, {"unit-linux-nextest-archive", "unit-macos-libtest-archive", "unit-windows-nextest-archive"})

    def test_sccache_backend_is_read_only_off_main_even_with_env_overrides(self):
        found = 0
        for file, job_id, workflow, job, step in steps():
            if not step.get("uses", "").startswith("mozilla-actions/sccache-action@"):
                continue
            found += 1
            with self.subTest(file=file, job=job_id):
                env = {**workflow.get("env", {}), **job.get("env", {}), **step.get("env", {})}
                backend = "${{ " + main_write_condition(file) + " && 'READ_WRITE' || 'READ_ONLY' }}"
                self.assertEqual(env.get("SCCACHE_GHA_RW_MODE"), backend)
                for later in job["steps"]:
                    overrides = later.get("env", {})
                    if "SCCACHE_GHA_RW_MODE" in overrides:
                        self.assertEqual(overrides["SCCACHE_GHA_RW_MODE"], backend)
                    self.assertNotIn("SCCACHE_GHA_RW_MODE=", later.get("run", ""))
                self.assertNotIn("github.ref", step.get("if", ""))
        self.assertGreater(found, 0)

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


class CacheRetentionTests(unittest.TestCase):
    run_env = {"GITHUB_REF": prune.MAIN, "GITHUB_RUN_ID": "127", "GITHUB_RUN_ATTEMPT": "2"}
    lane = "aft-rust-v1-linux-conformance-dev-test-wasm-timing-hooks-Linux-x64-aaaaaaaa"

    def entry(self, cache_id, minute, *, lane=None, ref=prune.MAIN, accessed="2026-11-24T12:29:59Z"):
        return {
            "id": cache_id,
            "key": f"{lane or self.lane}-{cache_id:08x}",
            "ref": ref,
            "created_at": f"2026-11-24T12:{minute:02d}:00Z",
            "last_accessed_at": accessed,
            "size_in_bytes": 100,
        }

    def test_main_prunes_two_and_three_generation_lanes_in_every_family(self):
        prefixes = {
            "aft-rust-v": "aft-rust-v1-linux-plugin-e2e-dev-wasm-Linux-x64",
            "v0-rust-unit-": "v0-rust-unit-macos-Darwin-arm64",
            "v0-rust-e2e-": "v0-rust-e2e-windows-stage-Windows_NT-x64",
            "v0-rust-release-": "v0-rust-release-linux-arm64-Linux-arm64",
            "aft-aarch64-pc-windows-msvc-": "aft-aarch64-pc-windows-msvc-unit-windows-cargo-Windows_NT-arm64",
        }
        listings = {}
        expected_deletes = []
        for i, (family, prefix) in enumerate(prefixes.items()):
            base = 10 * i
            two = prefix + "-aaaaaaaa"
            three = prefix + "-bbbbbbbb"
            listings[family] = [
                self.entry(base + 5, 1, lane=three),
                self.entry(base + 1, 8, lane=two),
                self.entry(base + 6, 8, lane=prefix + "-cccccccc"),
                self.entry(base + 7, 1, lane=prefix + "-cccccccc", accessed="2026-11-24T12:30:00Z"),
                self.entry(base + 2, 1, lane=two),
                self.entry(base + 3, 8, lane=three),
                self.entry(base + 4, 2, lane=three),
                self.entry(base + 8, 8, lane=prefix + "-dddddddd"),
            ]
            expected_deletes.extend(f"/actions/caches/{base + n}" for n in (2, 4, 5, 7))

        def replies(method, path, **params):
            if method == "DELETE":
                return None
            if path == "/actions/caches":
                return {"actions_caches": listings.get(params["key"], [])}
            if path == "/actions/runs/127/attempts/2":
                return {"run_started_at": "2026-11-24T18:00:00Z"}
            return {"active_caches_count": 15, "active_caches_size_in_bytes": 1500}

        api = Mock(side_effect=replies)
        with patch.dict(os.environ, self.run_env), redirect_stdout(io.StringIO()):
            prune.main(api)
        self.assertCountEqual([args[1] for args, _ in api.call_args_list if args[0] == "DELETE"],
                              expected_deletes)

    def test_prune_deletes_old_linux_generation_even_if_it_was_accessed_most_recently(self):
        older = self.entry(2, 1, accessed="2026-11-24T12:31:00Z")
        replacement = self.entry(1, 3, accessed="2026-11-24T12:30:00Z")

        def replies(method, path, **params):
            if method == "DELETE":
                return None
            if path == "/actions/caches":
                entries = [older, replacement] if params["key"] == "aft-rust-v" else []
                return {"actions_caches": entries}
            return {"run_started_at": "2026-11-24T12:00:00Z",
                    "active_caches_count": 2, "active_caches_size_in_bytes": 200}

        api = Mock(side_effect=replies)
        with patch.dict(os.environ, self.run_env), redirect_stdout(io.StringIO()), \
                patch.object(prune, "datetime", wraps=datetime) as clock:
            clock.now.return_value = datetime.fromisoformat("2026-11-24T12:32:00+00:00")
            prune.main(api)
        self.assertEqual([args[1] for args, _ in api.call_args_list if args[0] == "DELETE"],
                         ["/actions/caches/2"])

    def test_prune_handles_listing_overlap_ref_filter_and_delete_failure(self):
        entries = [
            self.entry(1, 1), self.entry(2, 2), self.entry(3, 8),
            self.entry(4, 5, ref="refs/heads/train/other"),
            self.entry(5, 8, lane=self.lane.replace("aft-rust-v1", "aft-rust-v2")),
        ]
        entries += [dict(self.entry(i, 8), key=f"aft-rust-v-not-swatinem-{i:08x}") for i in (6, 7)]
        api = Mock(side_effect=[
            {"actions_caches": entries[:4]},
            {"actions_caches": [entries[0], *entries[4:]]},
            {"actions_caches": []},
            OSError("read-only repository"), None,
        ])
        output = io.StringIO()
        with patch.object(prune, "PAGE_SIZE", 4), redirect_stdout(output):
            listed = prune.list_main_caches(api, "aft-rust-v")
            prune.prune_dependency_family(api, "aft-rust-v", listed)
        self.assertEqual(api.call_args_list, [
            call("GET", "/actions/caches", key="aft-rust-v", ref=prune.MAIN, per_page=4, page=1),
            call("GET", "/actions/caches", key="aft-rust-v", ref=prune.MAIN, per_page=4, page=2),
            call("GET", "/actions/caches", key="aft-rust-v", ref=prune.MAIN, per_page=4, page=3),
            call("DELETE", "/actions/caches/1"),
            call("DELETE", "/actions/caches/2"),
        ])
        self.assertIn(f"Kept {entries[2]['key']}", output.getvalue())
        self.assertIn(f"Deleted {entries[1]['key']}", output.getvalue())
        self.assertIn("read-only repository", output.getvalue())

    def test_workspace_retention_prunes_only_workspace_lanes_with_a_replacement(self):
        def target(entry_id, minute, lane):
            return dict(self.entry(entry_id, minute), key=f"aft-workspace-v1-{lane}-{'a' * 64}-{entry_id:040x}")

        listed = [target(10, 10, "linux-archive"), target(11, 12, "linux-archive"), target(12, 12, "macos-libtest"),
                  target(13, 1, "windows-x64-archive"), target(14, 2, "windows-x64-archive"),
                  self.entry(1, 1, lane="aft-rust-v1-linux-archive-test-wasm-hooks-Linux-x64-aaaaaaaa")]
        api = Mock()
        output = io.StringIO()
        with redirect_stdout(output):
            prune.prune_workspace_lanes(api, listed,
                                        datetime.fromisoformat("2026-11-24T12:09:00+00:00"))
        api.assert_called_once_with("DELETE", "/actions/caches/10")
        self.assertIn(f"{listed[1]['key']}: 100 compressed bytes", output.getvalue())

    def test_non_main_never_queries_the_cache_api(self):
        api = Mock()
        with patch.dict(os.environ, {"GITHUB_REF": "refs/pull/123/merge"}), redirect_stdout(io.StringIO()):
            prune.main(api)
        api.assert_not_called()

    def test_unavailable_api_is_nonfatal(self):
        api = Mock(side_effect=OSError("API unavailable"))
        output = io.StringIO()
        with patch.dict(os.environ, self.run_env), redirect_stdout(output):
            prune.main(api)
        self.assertTrue(all(args[0] == "GET" for args, _ in api.call_args_list))
        self.assertEqual(api.call_args_list[-2:], [call("GET", "/actions/runs/127/attempts/2"),
                                                  call("GET", "/actions/cache/usage")])
        self.assertIn("could not prune aft-rust-v: API unavailable", output.getvalue())
        self.assertIn("could not establish run start time: API unavailable", output.getvalue())
        self.assertIn("could not read repository total: API unavailable", output.getvalue())

    def test_failed_listing_is_nonfatal_and_still_reports_usage(self):
        api = Mock(side_effect=[
            {"actions_caches": [self.entry(2, 2), self.entry(3, 3)]},
            OSError("list unavailable"),
            *[{"actions_caches": []}] * 4,
            {"run_started_at": "2026-11-24T12:00:00Z"},
            {"actions_caches": []},
            {"active_caches_count": 3, "active_caches_size_in_bytes": 300},
        ])
        output = io.StringIO()
        with patch.object(prune, "PAGE_SIZE", 2), patch.dict(os.environ, self.run_env), redirect_stdout(output):
            prune.main(api)
        self.assertTrue(all(args[0] == "GET" for args, _ in api.call_args_list))
        self.assertIn("could not prune aft-rust-v: list unavailable", output.getvalue())
        self.assertIn("Repository cache total: 3 entries, 300 bytes", output.getvalue())

    def test_workflow_prune_is_main_only_and_not_required(self):
        workflow = ROOT / ".github/workflows/tests.yml"
        jobs = parser.parse_workflow(str(workflow))["jobs"]
        job = jobs["rust-cache-prune"]
        self.assertTrue(parser.is_cache_prune("rust-cache-prune", job))
        self.assertEqual(job["needs"], ["unit", "unit-windows-arm64", "unit-linux-task-scopes", "e2e", "search-quality-binary"])
        self.assertEqual(job["permissions"], {"contents": "read", "actions": "write"})
        self.assertTrue(job["continue-on-error"])
        required = (ROOT / ".github/required-checks.txt").read_text().splitlines()
        self.assertNotIn(job["name"], required)
        self.assertFalse(any("rust-cache-prune" in item for item in parser.scan(str(workflow))[0]))

    def test_each_pruned_lane_has_a_distinct_build_and_image_prefix(self):
        matches = {}
        for file, job_id, _, _, step in steps():
            if not step.get("uses", "").startswith("Swatinem/rust-cache@"):
                continue
            config = step.get("with", {})
            if not config.get("prefix-key", "").startswith("aft-rust-v"):
                continue
            lane = config["shared-key"].replace("${{ inputs.cargo_profile }}", "stage")
            with self.subTest(file=file, job=job_id):
                self.assertRegex(config["prefix-key"], r"^aft-rust-v[0-9]+$")
                self.assertEqual(config["env-vars"], "ImageOS")
                self.assertNotIn(lane, matches)
            matches[lane] = job_id
        self.assertTrue(matches)


class WorkspaceFreshnessTests(unittest.TestCase):
    def test_external_files_do_not_invalidate_unrelated_package_fingerprints(self):
        packages = {Path("crates/aft-base"): {"name": "aft-base"}, Path("crates/aft-subc"): {"name": "aft-subc"}}
        descriptor = Path("benchmarks/aft-search/slice-descriptors/example.json")
        self.assertEqual(workspace_cache.changed_packages({descriptor}, packages), set())
        self.assertEqual(
            workspace_cache.changed_packages({descriptor, Path("crates/aft-subc/src/lib.rs")}, packages),
            {"aft-subc"},
        )

    def test_changed_crate_requires_non_fresh_cargo_artifacts(self):
        manifest = str(Path("crates/changed/Cargo.toml"))
        expected = {
            manifest: {"name": "changed", "required": True},
            str(Path("crates/test-false/Cargo.toml")): {"name": "test-false", "required": False},
        }
        artifact = {"reason": "compiler-artifact", "manifest_path": manifest,
                    "target": {"name": "changed"}, "fresh": False}
        finished = {"reason": "build-finished", "success": True}
        with redirect_stdout(io.StringIO()):
            workspace_cache.verify(map(json.dumps, [artifact, finished]), expected)
        with self.assertRaisesRegex(ValueError, "Cargo reused a changed package: changed/changed"):
            workspace_cache.verify(map(json.dumps, [dict(artifact, fresh=True), finished]), expected)
        with self.assertRaisesRegex(ValueError, "Missing successful Cargo freshness evidence"):
            workspace_cache.verify(map(json.dumps, [finished]), expected)

    def test_invalidate_removes_only_changed_packages_in_both_fingerprint_layouts(self):
        unit = "0123456789abcdef"
        for layout in ("legacy", "cargo-1.100"):
            with self.subTest(layout=layout), tempfile.TemporaryDirectory() as tmp:
                target = Path(tmp) / "target"
                profile = target / "x86_64-pc-windows-msvc" / "debug"
                if layout == "legacy":
                    changed = profile / ".fingerprint" / f"aft-base-{unit}"
                    unchanged = profile / ".fingerprint" / f"aft-base-extra-{unit}"
                else:
                    changed = profile / "build" / "aft-base" / unit / "fingerprint"
                    unchanged = profile / "build" / "aft-base-extra" / unit / "fingerprint"
                changed.mkdir(parents=True)
                unchanged.mkdir(parents=True)

                workspace_cache.invalidate(target, {"aft-base"})

                self.assertFalse(changed.exists())
                self.assertTrue(unchanged.is_dir())

    def test_stamp_prunes_only_unobserved_units_in_both_fingerprint_layouts(self):
        artifact_hash, script_hash, run_hash, dormant_hash = (
            "1" * 16, "2" * 16, "3" * 16, "4" * 16,
        )
        for layout in ("legacy", "cargo-1.100"):
            with self.subTest(layout=layout), tempfile.TemporaryDirectory() as tmp:
                target = Path(tmp) / "target"
                profile = target / "debug"
                if layout == "legacy":
                    fingerprints = [profile / ".fingerprint" / f"aft-base-{unit}"
                                    for unit in (artifact_hash, script_hash, run_hash, dormant_hash)]
                    artifact = f"target/debug/deps/aft_base-{artifact_hash}.exe"
                    script = f"target/debug/build/aft-base-{script_hash}/build-script-build.exe"
                    out_dir = f"target/debug/build/aft-base-{run_hash}/out"
                else:
                    fingerprints = [profile / "build" / "aft-base" / unit / "fingerprint"
                                    for unit in (artifact_hash, script_hash, run_hash, dormant_hash)]
                    artifact = rf"target\debug\build\aft-base\{artifact_hash}\out\aft_base-{artifact_hash}.exe"
                    script = rf"target\debug\build\aft-base\{script_hash}\out\build_script_build.exe"
                    out_dir = rf"target\debug\build\aft-base\{run_hash}\out"
                for path in fingerprints:
                    path.mkdir(parents=True)
                messages = [
                    {"reason": "compiler-artifact", "filenames": [artifact]},
                    {"reason": "compiler-artifact", "filenames": [script]},
                    {"reason": "build-script-executed", "out_dir": out_dir},
                ]
                commit = "1" * 40
                with patch.object(workspace_cache, "checkout_commit", return_value=commit), redirect_stdout(io.StringIO()):
                    workspace_cache.stamp(target, map(json.dumps, messages))

                self.assertFalse(fingerprints[-1].exists())
                self.assertTrue(all(path.is_dir() for path in fingerprints[:-1]))
                self.assertEqual((target / workspace_cache.STAMP).read_text(encoding="ascii"), commit + "\n")

    def test_mtime_restore_marks_new_files_and_surviving_deleted_parents(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            changed, same, removed = (root / "a/new.rs", root / "b/lib.rs", root / "c/deleted/old.rs")
            for path in (changed, same):
                path.parent.mkdir()
                path.touch()
            removed.parent.parent.mkdir()
            # Use paths relative to the fixture root, like git ls-files.
            cwd = Path.cwd()
            try:
                os.chdir(root)
                workspace_cache.restore_mtimes({Path("a/new.rs"), Path("b/lib.rs")},
                                               {Path("a/new.rs"), Path("c/deleted/old.rs")})
            finally:
                os.chdir(cwd)
            self.assertEqual(same.stat().st_mtime, workspace_cache.OLD_TIME)
            self.assertGreater(changed.stat().st_mtime, workspace_cache.OLD_TIME)
            self.assertGreater(removed.parent.parent.stat().st_mtime, workspace_cache.OLD_TIME)

    def test_unknown_cache_commit_removes_the_entire_restored_target(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            target = Path(tmp) / "target"
            target.mkdir()
            commit = "1" * 40
            (target / workspace_cache.STAMP).write_text(commit, encoding="ascii")
            with patch.object(workspace_cache.subprocess, "run", return_value=Mock(returncode=1)):
                self.assertEqual(workspace_cache.restore(target, f"cache-{commit}"), {})
            self.assertFalse(target.exists())


if __name__ == "__main__":
    unittest.main()
