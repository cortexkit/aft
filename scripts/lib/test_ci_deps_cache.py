#!/usr/bin/env python3
"""What the stored dependency folders hold, when they are reused, and the daily check."""

from contextlib import redirect_stdout
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ci_deps_cache", ROOT / "scripts/ci-deps-cache.py")
assert SPEC is not None and SPEC.loader is not None
deps = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(deps)
GATES_SPEC = importlib.util.spec_from_file_location("workflow_gates", ROOT / "scripts/lib/workflow-gates.py")
assert GATES_SPEC is not None and GATES_SPEC.loader is not None
gates = importlib.util.module_from_spec(GATES_SPEC)
GATES_SPEC.loader.exec_module(gates)

LOCK = '''version = 4

[[package]]
name = "aft-base"
version = "0.74.0"
dependencies = ["serde"]

[[package]]
name = "aho-corasick"
version = "1.1.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
'''
OURS, SERDE, AHO = "1" * 16, "2" * 16, "3" * 16


def write(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("data", encoding="utf-8")


def files(target: Path) -> set[str]:
    return {path.relative_to(target).as_posix() for path in target.rglob("*") if path.is_file()}


class PruneTests(unittest.TestCase):
    def prune(self, paths: list[str]) -> tuple[set[str], tuple[int, int, int]]:
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            for path in paths:
                write(target / path)
            kept = deps.prune(target, set(deps.third_party_packages(LOCK)))
            return files(target), kept

    def test_only_third_party_units_survive_in_the_current_cargo_layout(self):
        for profile in ("debug", "x86_64-pc-windows-msvc/stage"):
            with self.subTest(profile=profile):
                third_party = {
                    f"{profile}/build/serde/{SERDE}/out/libserde-{SERDE}.rlib",
                    f"{profile}/build/serde/{SERDE}/fingerprint/lib-serde",
                    f"{profile}/build/aho-corasick/{AHO}/out/libaho_corasick-{AHO}.rlib",
                }
                left, (units, packages, size) = self.prune([
                    *third_party,
                    f"{profile}/build/aft-base/{OURS}/out/aft_base-{OURS}",
                    f"{profile}/build/aft-base/{OURS}/fingerprint/test-lib-aft_base",
                    f"{profile}/aft", f"{profile}/examples/probe", f"{profile}/incremental/aft_base/x",
                    "nextest/aft/junit.xml", ".rustc_info.json",
                ])
                self.assertEqual(left, third_party)
                self.assertEqual((units, packages, size), (2, 2, 3 * len("data")))

    def test_only_third_party_units_survive_in_the_older_cargo_layout(self):
        third_party = {
            f"debug/.fingerprint/serde-{SERDE}/lib-serde",
            f"debug/.fingerprint/aho-corasick-{AHO}/run-build-script-build-script-build",
            f"debug/build/aho-corasick-{AHO}/output",
            f"debug/deps/libserde-{SERDE}.rlib",
            f"debug/deps/serde-{SERDE}.d",
        }
        left, (units, packages, _) = self.prune([
            *third_party,
            f"debug/.fingerprint/aft-base-{OURS}/test-lib-aft_base",
            f"debug/build/aft-base-{OURS}/output",
            f"debug/deps/aft_base-{OURS}", f"debug/deps/libaft_base-{OURS}.rlib",
            # Named like a third-party crate but not one of its units.
            f"debug/deps/libserde-{OURS}.rlib",
            "debug/deps/unhashed",
        ])
        self.assertEqual(left, third_party)
        self.assertEqual((units, packages), (2, 2))

    def test_a_restored_folder_is_pruned_again_and_reported_in_one_line(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "target"
            write(target / f"debug/build/serde/{SERDE}/out/lib")
            write(target / f"debug/build/aft-base/{OURS}/out/aft_base")
            packages = [{"name": "aft-base"}]
            with patch.object(deps, "workspace_packages", return_value=packages):
                line = deps.restored(target, "linux-dev", "key-new", "key-old")
                self.assertEqual(files(target), {f"debug/build/serde/{SERDE}/out/lib"})
                self.assertEqual(line, "Stored dependencies: linux-dev match=older packages=1 units=1 size=0MB")
                self.assertIn("match=exact", deps.restored(target, "linux-dev", "key", "key"))
            self.assertEqual(deps.restored(target, "linux-dev", "key", ""),
                             "Stored dependencies: linux-dev match=none packages=0 units=0 size=0MB")


class KeyTests(unittest.TestCase):
    def package(self, **dependency) -> dict:
        return {"name": "aft-base", "features": {}, "dependencies": [{
            "name": "serde", "kind": None, "target": None, "features": [], "optional": False,
            "uses_default_features": True, "req": "^1", **dependency,
        }]}

    def test_digest_follows_third_party_crates_and_features_but_not_our_versions(self):
        digest = deps.dependency_digest(LOCK, [self.package()])
        self.assertEqual(digest, deps.dependency_digest(LOCK.replace("0.74.0", "0.75.0"), [self.package()]))
        self.assertNotEqual(digest, deps.dependency_digest(LOCK.replace("1.0.1", "1.0.2"), [self.package()]))
        self.assertNotEqual(digest, deps.dependency_digest(LOCK, [self.package(features=["derive"])]))
        ours = {"name": "aft-db", "path": "/checkout/crates/aft-db"}
        self.assertEqual(deps.dependency_digest(LOCK, [self.package(**ours, req="^0.74")]),
                         deps.dependency_digest(LOCK, [self.package(**ours, req="^0.75")]))

    def test_compiler_digest_covers_version_flags_and_image(self):
        def digest(rustc="rustc 1.100.1", **env):
            with patch.object(deps, "command", side_effect=[rustc, "cargo"]), \
                    patch.dict(os.environ, {"RUNNER_OS": "macOS", "ImageOS": "macos26", "RUSTFLAGS": "", **env}):
                return deps.compiler_digest()

        cwd = Path.cwd()
        os.chdir(ROOT)
        try:
            base = digest()
            self.assertNotEqual(base, digest(rustc="rustc 1.101.0"))
            self.assertNotEqual(base, digest(RUSTFLAGS="-D warnings"))
            self.assertNotEqual(base, digest(LIBSQLITE3_FLAGS="-DSQLITE_NO_SYNC"))
            self.assertNotEqual(base, digest(ImageOS="macos27"))
            # Both Linux images share the folder written on the older one.
            self.assertEqual(digest(RUNNER_OS="Linux", ImageOS="ubuntu22"),
                             digest(RUNNER_OS="Linux", ImageOS="ubuntu24"))
        finally:
            os.chdir(cwd)


class SqliteWithoutFlushesTests(unittest.TestCase):
    """Only Windows test builds may compile SQLite without its disk flushes."""

    ACTION = "./.github/actions/windows-ci-sqlite"

    def workflow(self, name: str) -> dict:
        return gates.parse_workflow(str(ROOT / ".github/workflows" / name))["jobs"]

    def test_only_these_jobs_use_it_and_nothing_else_sets_the_flag(self):
        listed = subprocess.check_output(
            ["git", "ls-files", ".github", ".cargo", "scripts", "Cargo.toml", "crates/*/Cargo.toml", "crates/*/build.rs"],
            cwd=ROOT, encoding="utf-8").splitlines()
        self.assertIn(".github/workflows/release.yml", listed)
        text = {path: (ROOT / path).read_text(encoding="utf-8", errors="replace") for path in listed if (ROOT / path).is_file()}
        self.assertEqual({path for path in text if re.search(r"LIBSQLITE3_FLAGS|SQLITE_NO_SYNC", text[path])}, {
            ".github/actions/windows-ci-sqlite/action.yml", ".github/workflows/_unit-suite.yml",
            "scripts/ci-deps-cache.py", "scripts/lib/test_ci_deps_cache.py"})
        self.assertEqual({path for path in text if path.startswith(".github/") and "uses: " + self.ACTION in text[path]}, {
            ".github/workflows/_unit-suite.yml", ".github/workflows/cost-gate.yml", ".github/workflows/dependency-cache.yml"})
        jobs = self.workflow("_unit-suite.yml")
        users = {name for name, job in jobs.items() for step in job.get("steps", []) if step.get("uses") == self.ACTION}
        self.assertEqual(users, {"unit-windows-nextest-archive", "unit-windows-native-inputs",
                                 "unit-windows-watcher", "unit-windows-bash"})
        readers = {name for name, job in jobs.items() for step in job.get("steps", [])
                   if "windows-x64-dev" in str(step.get("with", {}).get("folder"))}
        self.assertEqual(users, readers, "readers of the Windows test crates must build SQLite the same way")

    def test_the_program_of_the_bash_end_to_end_test_flushes(self):
        steps = self.workflow("_unit-suite.yml")["unit-windows-bash"]["steps"]
        [build] = [step for step in steps if "cargo " in step.get("run", "")]
        self.assertEqual(build["env"]["LIBSQLITE3_FLAGS"], "")

    def test_it_comes_before_the_key_and_leaves_the_end_to_end_folder_alone(self):
        for name, job, condition in (("dependency-cache.yml", "save", "endsWith(matrix.folder, '-dev')"),
                                     ("cost-gate.yml", "stress-tests", None), ("_unit-suite.yml", "unit-windows-watcher", None)):
            with self.subTest(workflow=name):
                steps = self.workflow(name)[job]["steps"]
                [setting] = [index for index, step in enumerate(steps) if step.get("uses") == self.ACTION]
                self.assertEqual(steps[setting].get("if"), condition)
                key = next(index for index, step in enumerate(steps)
                           if step.get("id") == "key" or str(step.get("uses", "")).endswith("deps-cache-restore"))
                self.assertLess(setting, key)


class ReplaceTests(unittest.TestCase):
    def test_deletes_only_mains_other_copies_of_the_folder(self):
        entries = [
            {"id": 1, "ref": deps.MAIN, "key": "aft-deps-v1-linux-dev-old", "size_in_bytes": 5},
            {"id": 2, "ref": deps.MAIN, "key": "aft-deps-v1-linux-dev-new", "size_in_bytes": 5},
            {"id": 3, "ref": "refs/heads/ci-speed/x", "key": "aft-deps-v1-linux-dev-old", "size_in_bytes": 5},
        ]
        calls = []

        def api(method, endpoint, **params):
            calls.append((method, endpoint, params.get("key")))
            return json.dumps({"actions_caches": entries}).encode() if method == "GET" else b""

        with redirect_stdout(io.StringIO()):
            deps.replace("linux-dev", "aft-deps-v1-linux-dev-new", api)
        self.assertEqual(calls, [("GET", "/actions/caches", "aft-deps-v1-linux-dev-"),
                                 ("DELETE", "/actions/caches/1", None)])


def job_log(match: str, compiled: int) -> str:
    lines = [f"2026-12-25T06:46:12Z Stored dependencies: linux-dev match={match} packages=500 units=900 size=3000MB"]
    lines += [f"2026-12-25T06:46:21Z \x1b[1m\x1b[92m   Compiling\x1b[0m crate{i} v1.0.{i}" for i in range(compiled)]
    lines += ["2026-12-25T06:46:21Z    Compiling cortexkit-sandbox v0.3.10 (https://github.com/cortexkit/commons?rev=9#9)",
              "2026-12-25T06:46:22Z    Compiling aft-base v0.74.0 (/home/runner/work/aft/aft/crates/aft-base)",
              r"2026-12-25T06:46:22Z    Compiling aft-db v0.74.0 (D:\a\aft\aft\crates\aft-db)"]
    return "\n".join(lines)


class HealthTests(unittest.TestCase):
    def test_a_job_counts_third_party_crates_it_still_compiled(self):
        result = deps.job_result(job_log("exact", 20))
        self.assertEqual((result["folder"], result["match"], result["compiled"]), ("linux-dev", "exact", 21))
        self.assertTrue(result["served"])
        # A folder that Cargo rejects is as useless as a missing one.
        self.assertFalse(deps.job_result(job_log("exact", 400))["served"])
        self.assertFalse(deps.job_result(job_log("none", 0))["served"])
        self.assertIsNone(deps.job_result("no marker"))

    def health(self, runs: list[list[str]]) -> tuple[int, str]:
        def api(method, endpoint, **params):
            self.assertEqual(method, "GET")
            if endpoint.endswith("/tests.yml/runs"):
                self.assertEqual(params["event"], "push")
                listed = [{"id": 99, "conclusion": "cancelled", "head_sha": "c" * 40, "head_branch": "main"},
                          # No jobs are defined for this run, so reading it fails the test.
                          {"id": 98, "conclusion": "success", "head_sha": "b" * 40, "head_branch": "ci-speed/x"}]
                listed += [{"id": i, "conclusion": "success", "head_sha": "a" * 40,
                            "head_branch": "train/post1" if i % 2 else "main"} for i in range(len(runs))]
                return json.dumps({"workflow_runs": listed}).encode()
            parts = endpoint.split("/")
            if parts[2] == "runs":
                run = int(parts[3])
                return json.dumps({"jobs": [
                    {"id": run * 100 + n, "name": f"build {n}",
                     "steps": [{"name": deps.RESTORE_STEP, "conclusion": "success"}]}
                    for n in range(len(runs[run]))
                ] + [{"id": 9999, "name": "no build", "steps": []}]}).encode()
            run, job = divmod(int(parts[3]), 100)
            return runs[run][job].encode()

        output = io.StringIO()
        with redirect_stdout(output):
            status = deps.health(api)
        return status, output.getvalue()

    def test_fails_only_when_three_main_or_train_runs_in_a_row_got_nothing(self):
        good, bad = [job_log("exact", 10)] * 3, [job_log("none", 500)] * 2 + [job_log("exact", 10)]
        status, output = self.health([bad, bad, bad, good])
        self.assertEqual(status, 1)
        self.assertIn("::error title=Stored dependencies save nothing::", output)
        self.assertIn("1 of 3 builds used a stored folder", output)
        self.assertEqual(self.health([bad, bad, good, bad])[0], 0)
        self.assertEqual(self.health([bad, bad])[0], 0, "too few runs to judge")
        # Runs from before the stored folders have no marker and don't count.
        self.assertEqual(self.health([bad, bad, [], bad])[0], 1)


class GitHubRequests(unittest.TestCase):
    def ask(self, method, *answers):
        """Ask GitHub once, with these status codes as its answers in order."""
        asked = []

        class Opener:
            def open(self, req, timeout):
                asked.append(req)
                code = answers[len(asked) - 1]
                if code != 200:
                    raise deps.HTTPError(req.full_url, code, "", None, io.BytesIO())
                return io.BytesIO(b"read")

        env = {"GITHUB_API_URL": "https://api.example", "GITHUB_REPOSITORY": "o/r", "GH_TOKEN": "t"}
        with patch.object(deps, "build_opener", lambda _: Opener()), \
                patch.object(deps.time, "sleep"), patch.dict(os.environ, env):
            try:
                return deps.github(method, "/x"), len(asked)
            except deps.HTTPError as error:
                error.close()
                return error.code, len(asked)

    def test_a_read_that_github_cannot_serve_is_tried_again(self):
        self.assertEqual(self.ask("GET", 502, 200), (b"read", 2))
        self.assertEqual(self.ask("GET", 502, 503, 502), (502, 3))
        self.assertEqual(self.ask("GET", 404), (404, 1))

    def test_a_delete_is_sent_once(self):
        self.assertEqual(self.ask("DELETE", 502), (502, 1))


if __name__ == "__main__":
    unittest.main()
