#!/usr/bin/env python3
"""Every file that names AFT's version names the same one."""

import os
import subprocess
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class VersionSyncTest(unittest.TestCase):
    def test_no_file_waits_for_a_version_change(self):
        version = tomllib.loads((ROOT / "crates/aft/Cargo.toml").read_text())["package"]["version"]
        out = subprocess.run(
            ["node", "scripts/version-sync.mjs", "--from-tag", "--check"],
            cwd=ROOT, check=True, capture_output=True, text=True,
            env={**os.environ, "GITHUB_REF_NAME": f"v{version}"},
        ).stdout
        self.assertIn(f"{Path('crates/aft/Cargo.toml')}:", out)
        self.assertRegex(out, r"\b0 update\(s\)", out)

    def test_wrong_and_malformed_tags_are_refused_without_writing(self):
        manifest = ROOT / "crates/aft/Cargo.toml"
        before = manifest.read_bytes()
        for tag, reason in (("v999.0.0-rc.1", "Cargo versions do not match"),
                            ("v1.0.0-rc..1", "Invalid semver"), ("main", "v-prefixed")):
            with self.subTest(tag=tag):
                result = subprocess.run(
                    ["node", "scripts/version-sync.mjs", "--from-tag", "--check"], cwd=ROOT,
                    capture_output=True, text=True, env={**os.environ, "GITHUB_REF_NAME": tag},
                )
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(reason, result.stderr)
                self.assertEqual(manifest.read_bytes(), before)


if __name__ == "__main__":
    unittest.main()
