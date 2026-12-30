#!/usr/bin/env python3
"""Every file that names AFT's version names the same one."""

import json
import re
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class VersionSyncTest(unittest.TestCase):
    def test_no_file_waits_for_a_version_change(self):
        version = json.loads((ROOT / "packages/aft-cli/package.json").read_text())["version"]
        out = subprocess.run(
            ["node", "scripts/version-sync.mjs", version, "--dry-run"],
            cwd=ROOT, check=True, capture_output=True, text=True,
        ).stdout
        self.assertIn("bun.lock:", out)
        self.assertRegex(out, r"\b0 update\(s\)", out)

    def test_an_old_version_in_the_lockfile_is_found(self):
        lock = (ROOT / "bun.lock").read_text()
        count = len(re.findall(r'"name": "@cortexkit/aft(?:-bridge|-opencode|-pi)?",\s*"version"', lock))
        count += len(re.findall(r'"@cortexkit/aft-[\w-]+": "\d', lock))
        out = subprocess.run(
            ["node", "scripts/version-sync.mjs", "999.0.0", "--dry-run"],
            cwd=ROOT, check=True, capture_output=True, text=True,
        ).stdout
        listed = out.split("bun.lock:\n", 1)[1].split("\n\n", 1)[0].splitlines()
        self.assertEqual(len([line for line in listed if "999.0.0" in line]), count)
        self.assertGreater(count, 10)


if __name__ == "__main__":
    unittest.main()
