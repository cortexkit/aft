#!/usr/bin/env python3
"""Tests for scripts/build-pi-changelog.mjs."""

import json
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "build-pi-changelog.mjs"


class BuildPiChangelogTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        self.notes = self.root / "notes"
        self.notes.mkdir()
        self.output = self.root / "CHANGELOG.md"
        self.package_json = self.root / "package.json"
        self.write_package("0.0.0")

    def write_package(self, version):
        self.package_json.write_text(json.dumps({"name": "@cortexkit/aft-pi", "version": version}))

    def write_note(self, name, text):
        (self.notes / name).write_text(text)

    def run_script(self, *extra):
        return subprocess.run(
            [
                "node",
                str(SCRIPT),
                "--notes-dir",
                str(self.notes),
                "--package-json",
                str(self.package_json),
                "--output",
                str(self.output),
                *extra,
            ],
            capture_output=True,
            text=True,
        )

    def test_order_mapping_and_first_formatted_version(self):
        self.write_note("v0.57.0.md", "# v0.57.0\n\n## Added\n\n- too old\n")
        self.write_note("v0.58.0.md", "# v0.58.0\n\n## New\n\n- first kept\n")
        self.write_note("v0.59.0.md", "# v0.59.0\n\n## Changed\n\n- middle\n")
        self.write_note("v0.60.0.md", "# v0.60.0 (a.k.a. freeform suffix)\n\n## Fixed\n\n- newest\n")
        self.write_package("0.60.0")

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        changelog = self.output.read_text()

        # Newest first, pre-0.58.0 left out.
        headings = [line for line in changelog.splitlines() if line.startswith("## [")]
        self.assertEqual(headings, ["## [0.60.0]", "## [0.59.0]", "## [0.58.0]"])
        self.assertNotIn("too old", changelog)
        # Source title lines are replaced by the version heading.
        self.assertNotIn("# v0.60.0", changelog)
        # `## New` maps to Pi's `### Added`; other sections keep their name.
        self.assertIn("### Added\n\n- first kept", changelog)
        self.assertIn("### Changed\n\n- middle", changelog)
        self.assertIn("### Fixed\n\n- newest", changelog)

    def test_heading_inside_a_code_block_is_not_demoted(self):
        self.write_note(
            "v0.58.0.md",
            "# v0.58.0\n\n## Changed\n\n```markdown\n## not a heading\n```\n\n~~~\n## also not\n~~~\n\n## Fixed\n\n- after fences\n",
        )
        self.write_package("0.58.0")

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        changelog = self.output.read_text()
        self.assertIn("## not a heading", changelog)
        self.assertNotIn("### not a heading", changelog)
        self.assertIn("## also not", changelog)
        self.assertIn("### Fixed\n\n- after fences", changelog)

    def test_missing_version_fails_by_default(self):
        self.write_note("v0.58.0.md", "# v0.58.0\n\n## Added\n\n- old\n")
        self.write_package("9.9.9")

        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("v9.9.9.md", result.stderr)
        self.assertFalse(self.output.exists())

    def test_rehearsal_leaves_missing_version_out(self):
        self.write_note("v0.58.0.md", "# v0.58.0\n\n## Added\n\n- old\n")
        self.write_package("9.9.9-rehearsal.1.2")

        result = self.run_script("--allow-missing-version")
        self.assertEqual(result.returncode, 0, result.stderr)
        changelog = self.output.read_text()
        self.assertNotIn("9.9.9", changelog)
        self.assertIn("## [0.58.0]", changelog)

    def test_prerelease_version_uses_base_release_notes(self):
        self.write_note("v0.60.0.md", "# v0.60.0\n\n## Added\n\n- x\n")
        self.write_package("0.60.0-rehearsal.7.1")

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("## [0.60.0]", self.output.read_text())


if __name__ == "__main__":
    unittest.main()
