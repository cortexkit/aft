from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import previous_causes


def release(tag, date, **kw):
    return {"tag_name": tag, "id": 0, "published_at": date, "draft": False, "prerelease": False} | kw


class PreviousCausesTests(unittest.TestCase):
    def test_selects_public_ancestor_and_skips_candidate_and_prereleases(self):
        releases = [release("v0.1.0", "2026-01-01"), release("v0.2.0", "2026-01-03"),
                    release("v0.3.0", "2026-01-04", prerelease=True), release("v0.4.0", "2026-01-05")]
        refs = {b"refs/tags/v0.1.0": b"tag", b"refs/tags/v0.1.0^{}": b"ancestor", b"refs/tags/v0.2.0": b"other"}
        self.assertEqual(previous_causes.previous_tag(releases, "v0.4.0", refs, {b"ancestor"}), "v0.1.0")
        del refs[b"refs/tags/v0.2.0"]
        with self.assertRaisesRegex(ValueError, "v0.2.0 has no Git tag"):
            previous_causes.previous_tag(releases, "v0.4.0", refs, {b"ancestor"})

    def test_reads_tagged_bytes_with_empty_list_only_for_an_existing_old_tag(self):
        scratch = Path(__file__).resolve().parents[2] / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as root:
            def git(*args):
                return subprocess.check_output(["git", "-C", root, *args], stderr=subprocess.PIPE)

            git("init", "-q")
            git("config", "user.name", "Catalog Test")
            git("config", "user.email", "test@example.invalid")
            git("commit", "-qm", "old release", "--allow-empty")
            git("tag", "v0.1.0")
            contents = b'{"schema":"cortexkit.causes/v1","owner":"aft","causes":[]}\n\n'
            (Path(root) / previous_causes.ASSET).write_bytes(contents)
            git("add", previous_causes.ASSET)
            git("commit", "-qm", "publish causes")
            git("tag", "v0.2.0")
            (Path(root) / previous_causes.ASSET).unlink()
            with patch.object(previous_causes, "git", git):
                self.assertEqual(previous_causes.catalog_at("v0.1.0"), previous_causes.EMPTY_LIST)
                self.assertEqual(previous_causes.catalog_at("v0.2.0"), contents)
                with self.assertRaises(subprocess.CalledProcessError):
                    previous_causes.catalog_at("v0.3.0")
