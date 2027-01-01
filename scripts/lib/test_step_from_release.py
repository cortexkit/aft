"""Offline checks for the compatibility fixture's isolation and rollback helpers."""

import os
from pathlib import Path
import runpy
import sqlite3
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = runpy.run_path(str(ROOT / "scripts/step-from-release.py"))


class StepFromReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        folder = tempfile.TemporaryDirectory(prefix="step-from-release-", dir=scratch)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def test_release_matrix_uses_tested_artifacts_and_names_the_required_jobs(self):
        parse = runpy.run_path(str(ROOT / "scripts/lib/workflow-gates.py"))["parse_workflow"]
        selector = runpy.run_path(str(ROOT / "scripts/release-tested-run.py"))
        jobs = parse(ROOT / ".github/workflows/release.yml")["jobs"]
        matrix = jobs["step-from-release"]
        platforms = matrix["strategy"]["matrix"]["include"]
        self.assertEqual({row["platform"]: row["artifact"] for row in platforms}, {
            "linux-x64": "tested-linux-x64", "darwin-arm64": "tested-darwin-arm64", "windows-x64": "tested-win32-x64",
        })
        self.assertEqual({matrix["name"].replace("${{ matrix.platform }}", row["platform"]) for row in platforms},
                         set(selector["COMPATIBILITY_JOBS"]))
        self.assertEqual(set(matrix["needs"]), {"e2e-darwin-arm64", "e2e-linux-x64", "e2e-win32-x64"})
        self.assertIn("step-from-release", jobs["rehearse-publish"]["needs"])
        for job in ("publish-crates", "github-release"):
            self.assertIn("tested-run", jobs[job]["needs"])
            self.assertIn("needs.tested-run.result == 'success'", jobs[job]["if"])

    def test_isolates_every_data_path_and_does_not_inherit_connection_overrides(self):
        home, scratch = self.root / "real-home", self.root / "trial"
        home.mkdir()
        original = {"HOME": str(home), "USERPROFILE": str(home), "PATH": os.defpath,
                    "SUBC_CONNECTION_FILE": str(home / "connection"), "AFT_STORAGE_DIR": str(home / "store"),
                    "GITHUB_TOKEN": "must-not-be-exported", "GIT_DIR": str(home / "actual-project")}
        with patch.dict(os.environ, original, clear=True):
            env = SCRIPT["isolated_environment"](scratch)
            for key in (*SCRIPT["HOME_DIRS"], "AFT_STORAGE_DIR"):
                self.assertTrue(Path(env[key]).is_relative_to(scratch), (key, env[key]))
            for key in ("SUBC_CONNECTION_FILE", "GITHUB_TOKEN", "GIT_DIR"):
                self.assertNotIn(key, env)
            with self.assertRaisesRegex(ValueError, "overlaps a real home"):
                SCRIPT["isolated_environment"](home)
            self.assertEqual(list(home.iterdir()), [])
            with self.assertRaises(FileExistsError):
                SCRIPT["isolated_environment"](scratch)

    def test_rollback_restores_the_database_but_not_its_neighbors(self):
        database, copy = self.root / "aft.db", self.root / "rollback.db"
        with sqlite3.connect(database) as db:
            db.execute("CREATE TABLE fixture (value TEXT)")
            db.execute("INSERT INTO fixture VALUES ('old')")
        db.close()

        SCRIPT["save_database"](database, copy)
        with sqlite3.connect(database) as db:
            db.execute("UPDATE fixture SET value = 'new'")
        db.close()
        floor = self.root / "reader-floor.json"
        floor.write_bytes(b"new floor")
        sidecars = [self.root / (database.name + suffix) for suffix in ("-wal", "-shm", "-journal")]
        for sidecar in sidecars:
            sidecar.write_bytes(b"new sidecar")
        SCRIPT["restore_database"](database, copy)
        for sidecar in sidecars:
            self.assertFalse(sidecar.exists(), sidecar.name)
        self.assertEqual(floor.read_bytes(), b"new floor")
        with sqlite3.connect(database) as db:
            self.assertEqual(db.execute("SELECT value FROM fixture").fetchall(), [("old",)])
        db.close()

    def test_command_output_uses_the_captured_page_when_present(self):
        task_output = SCRIPT["task_output"]
        self.assertEqual(task_output({"output_preview": "shown 0 of 1 lines (cap)", "output_page_text": "fixture\n"}),
                         "fixture\n")
        self.assertEqual(task_output({"output_preview": "legacy fixture\n"}), "legacy fixture\n")


if __name__ == "__main__":
    unittest.main()
