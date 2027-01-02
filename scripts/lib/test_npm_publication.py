"""scripts/publish-npm.sh against a stand-in npm that remembers what it was asked."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NPM = """#!/usr/bin/env bash
echo "$PWD: $*" >> "$CALLS"
case "$1" in
  view) grep -qxF "$2" "$SHOWN" ;;
  publish)
    name=$(basename "$PWD")
    case "$name" in
      reviewed) echo 'npm error 409 Conflict - Cannot publish over previously staged version "1.2.3".' >&2; exit 1 ;;
      refused) echo 'npm error 403 Forbidden' >&2; exit 1 ;;
    esac
    echo "+ $name" ;;
esac
"""


@unittest.skipIf(os.name == "nt", "releases are published from Linux")
class NpmPublication(unittest.TestCase):
    def publish(self, *names, shown=()):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            (root / "bin").mkdir()
            npm = root / "bin/npm"
            npm.write_text(NPM)
            npm.chmod(0o755)
            for name in names:
                (root / name).mkdir()
                (root / name / "package.json").write_text(json.dumps({"name": f"@test/{name}", "version": "1.2.3"}))
            (root / "shown").write_text("".join(f"@test/{name}@1.2.3\n" for name in shown))
            (root / "calls").touch()
            result = subprocess.run(
                [ROOT / "scripts/publish-npm.sh", *names], cwd=root, text=True, capture_output=True,
                env={**os.environ, "PATH": f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                     "SHOWN": str(root / "shown"), "CALLS": str(root / "calls")},
            )
            calls = (root / "calls").read_text().splitlines()
            published = [line.split(": ", 1)[0].rsplit("/", 1)[1] for line in calls if ": publish" in line]
            self.assertTrue(all(line.endswith("publish --access public --provenance") for line in calls if ": publish" in line))
            return result, published

    def test_publishes_each_folder_and_skips_what_npm_shows(self):
        result, published = self.publish("one", "two", "three", shown=["two"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(published, ["one", "three"])
        self.assertIn("::notice::@test/two@1.2.3 already published; skipping", result.stdout)

    def test_a_version_that_npm_still_reviews_is_no_failure(self):
        result, published = self.publish("reviewed", "after")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(published, ["reviewed", "after"])
        self.assertIn("::warning::npm has @test/reviewed@1.2.3 but is still reviewing it", result.stdout)

    def test_any_other_refusal_stops_the_release(self):
        result, published = self.publish("refused", "after")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(published, ["refused"])
        self.assertIn("403 Forbidden", result.stdout)

    def test_every_npm_publish_of_a_release_goes_through_the_script(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        direct = [line.strip() for line in workflow.splitlines()
                  if "npm publish" in line and "--dry-run" not in line and not line.lstrip().startswith("#")]
        self.assertEqual(direct, [])
        for folder in ("aft-bridge", "opencode-plugin", "pi-plugin", "aft-cli"):
            self.assertIn(f"bash scripts/publish-npm.sh packages/{folder}\n", workflow)


if __name__ == "__main__":
    unittest.main()
