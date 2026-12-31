"""Offline tests for selecting and unpacking the previous installer."""

import hashlib
from io import BytesIO
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile, ZipInfo

import previous_public_release as releases


class PreviousPublicReleaseTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(__file__).resolve().parents[2] / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        folder = tempfile.TemporaryDirectory(prefix="previous-release-", dir=scratch)
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def test_selects_by_publication_and_excludes_candidate_and_nonpublic_versions(self):
        def release(number, stamp, **overrides):
            return {"tag_name": f"v0.75.{number}", "id": number, "published_at": stamp,
                    "draft": False, "prerelease": False, **overrides}

        candidates = [release(5, "2026-01-03"), release(7, "2026-01-09", draft=True),
                      release(6, "2026-01-08", prerelease=True), release(3, "2026-01-04"),
                      release(8, "2026-01-07")]
        self.assertEqual(releases.previous_release(candidates, "v0.75.8")["tag_name"], "v0.75.3")
        with self.assertRaisesRegex(ValueError, "no public AFT release"):
            releases.previous_release([candidates[-1]], "v0.75.8")

    def test_last_release_without_the_required_sidecar_does_not_fall_back(self):
        latest = {"tag_name": "v0.75.9", "id": 9, "published_at": "2026-01-03",
                  "draft": False, "prerelease": False, "assets": [{"name": "ck-aft-linux-x64.zip"}]}
        with patch.object(releases, "list_releases", return_value=[latest]), patch.object(releases, "fetch") as fetch:
            with self.assertRaisesRegex(ValueError, r"v0.75.9.*ck-aft-linux-x64\.zip\.sha256"):
                releases.download("v0.76.0", "linux-x64", Path("unused"))
            fetch.assert_not_called()

    def test_prerelease_candidate_uses_the_previous_stable_installer(self):
        published = {"tag_name": "v0.82.0", "id": 82, "published_at": "2026-01-03",
                     "draft": False, "prerelease": False, "assets": []}
        argv = ["previous_public_release.py", "--candidate", "v1.0.0-rc.1", "--target", "linux-x64", str(self.root)]
        with patch("sys.argv", argv), patch.object(releases, "list_releases", return_value=[published]), \
                patch("sys.stderr") as stderr:
            self.assertEqual(releases.main(), 1)
            self.assertIn("v0.82.0 is the last public release", stderr.write.call_args_list[0].args[0])

    def test_downloads_the_checked_installer_with_or_without_legacy_raw_assets(self):
        filename = "ck-aft-linux-x64.zip"
        archive = BytesIO()
        with ZipFile(archive, "w") as zipped:
            zipped.writestr("ck-aft", b"public program")
        zipped = archive.getvalue()
        files = {filename: zipped,
                 filename + ".sha256": f"{hashlib.sha256(zipped).hexdigest()}  {filename}\n".encode()}
        for tag, legacy in (("v0.82.0", ["aft-linux-x64", "checksums.sha256"]), ("v1.0.0", [])):
            with self.subTest(tag=tag):
                release = {"tag_name": tag, "id": 82, "published_at": "2026-01-03",
                           "draft": False, "prerelease": False,
                           "assets": [{"name": name} for name in [*files, *legacy]]}
                base = f"https://github.com/cortexkit/aft/releases/download/{tag}"

                def fetch(url, consume):
                    return consume(BytesIO(files[url.removeprefix(base + "/")]))

                with patch.object(releases, "list_releases", return_value=[release]), \
                        patch.object(releases, "fetch", side_effect=fetch) as requested:
                    actual_tag, program = releases.download("v1.1.0-rc.1", "linux-x64", self.root / tag)
                self.assertEqual(actual_tag, tag)
                self.assertEqual(program.read_bytes(), b"public program")
                self.assertEqual([call.args[0] for call in requested.call_args_list],
                                 [f"{base}/{filename}.sha256", f"{base}/{filename}"])

    def test_checksum_is_bound_to_both_archive_name_and_bytes(self):
        archive = self.root / "ck-aft-linux-x64.zip"
        archive.write_bytes(b"public installer bytes")
        digest = hashlib.sha256(b"public installer bytes").hexdigest()
        sidecar = f"{digest}  ck-aft-linux-x64.zip\n".encode()
        releases.verified_archive(archive, sidecar)
        with self.assertRaisesRegex(ValueError, "expected a checksum for"):
            releases.verified_archive(archive, sidecar.replace(b"linux", b"other"))
        archive.write_bytes(b"different bytes")
        with self.assertRaisesRegex(ValueError, "expected SHA-256"):
            releases.verified_archive(archive, sidecar)

    def test_keeps_app_structure_and_windows_launcher(self):
        for target, names, binary in (
            ("windows-x64", {"ck-aft.exe", "aft-mxc-launch.exe"}, "ck-aft.exe"),
            ("darwin-arm64", {f"Code Tools.app/{name}" for name in releases.APP_FILES},
             "Code Tools.app/Contents/MacOS/ck-aft"),
        ):
            with self.subTest(target=target):
                root = self.root / target
                root.mkdir()
                with ZipFile(root / "input.zip", "w") as archive:
                    outside = "Code Tools.app/../../outside" if target == "darwin-arm64" else "../outside"
                    for name in names | {outside}:
                        archive.writestr(name, f"payload {name}")
                program = releases.extract_program(root / "input.zip", target, root / "out")
                self.assertEqual(program, root / "out" / binary)
                self.assertEqual(program.read_text(), f"payload {binary}")
                self.assertFalse((root / "outside").exists())
                self.assertEqual({p.relative_to(root / "out").as_posix() for p in (root / "out").rglob("*")
                                  if p.is_file()}, names)

    def test_refuses_a_symbolic_link_in_place_of_the_program(self):
        entry = ZipInfo("ck-aft")
        entry.create_system = 3
        entry.external_attr = (stat.S_IFLNK | 0o777) << 16
        with ZipFile(self.root / "input.zip", "w") as archive:
            archive.writestr(entry, "elsewhere")
        with self.assertRaisesRegex(ValueError, "not a nonempty regular file"):
            releases.extract_program(self.root / "input.zip", "linux-x64", self.root / "out")


if __name__ == "__main__":
    unittest.main()
