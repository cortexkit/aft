#!/usr/bin/env python3
"""Reject native release handoffs with different code, profile, compiler or paths."""

import importlib.util
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location("native_release", Path(__file__).resolve().parents[1] / "native-release-artifact.py")
assert SPEC is not None and SPEC.loader is not None
native = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(native)


def facts():
    return {"schema": 1, "git_sha": "a" * 40, "profile": "release", "target": "aarch64-apple-darwin",
            "package_version": "0.59.0", "profile_manifest_sha256": "b" * 64,
             "env": {"RUSTFLAGS": ""}, "rust_version": "1.99.0",
             "rust_verbose": "rustc 1.99.0\nhost: aarch64-apple-darwin"}


@contextmanager
def handoff(kind="library", target="aarch64-apple-darwin", explicit=False):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        source = root / "Cargo.toml"
        source.write_bytes(b"tracked source before transfer")
        clocks = {"Cargo.toml": {"mtime_ns": source.stat().st_mtime_ns,
                                "sha256": hashlib.sha256(source.read_bytes()).hexdigest()}}
        directory = root / "target" / target / "release" if explicit else root / "target/release"
        directory.mkdir(parents=True)
        filename = "aft.exe" if target.endswith("windows-msvc") else "aft"
        product = directory / ("libaft.rlib" if kind == "library" else filename)
        product.write_bytes(b"compiled native release output")
        if kind == "binary" and target.endswith("windows-msvc"):
            product.with_name("aft-mxc-launch.exe").write_bytes(b"compiled MXC launcher")
        archive = root / "handoff.tar"
        expected = {**facts(), "target": target, "profile_manifest_sha256": native.digest(source)}
        with patch.object(native, "ROOT", root), patch.object(native, "facts", return_value=expected), \
                patch.object(native, "input_clocks", return_value=clocks), \
                patch.object(native, "manifest_digest", return_value=expected["profile_manifest_sha256"]):
            argv = ["native-release-artifact.py", f"pack-{kind}", "--archive", str(archive)]
            if explicit:
                argv += ["--target", target]
            with patch("sys.argv", argv):
                native.main()
            yield root, archive, product, clocks


def unpack(archive, kind="library"):
    with patch("sys.argv", ["native-release-artifact.py", f"unpack-{kind}", "--archive", str(archive)]):
        native.main()


class NativeReleaseArtifactTests(unittest.TestCase):
    def test_manifest_digest_ignores_checkout_line_endings(self):
        # A Windows build checks out Cargo.toml with CRLF; publication on Linux
        # sees LF. Both must record the same digest for the same commit.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            env = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_SYSTEM": os.devnull}
            run = lambda *args: subprocess.run(args, cwd=root, env=env, check=True, capture_output=True)
            run("git", "init", "-q")
            (root / "Cargo.toml").write_bytes(b"[workspace]\nmembers = []\n")
            run("git", "add", "Cargo.toml")
            run("git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "init")
            with patch.object(native, "ROOT", root):
                committed = native.manifest_digest()
                (root / "Cargo.toml").write_bytes(b"[workspace]\r\nmembers = []\r\n")
                self.assertEqual(native.manifest_digest(), committed)
            self.assertEqual(committed, hashlib.sha256(b"[workspace]\nmembers = []\n").hexdigest())

    def test_library_handoff_restores_compiled_output_and_verified_source_clock(self):
        with handoff() as (root, archive, product, clocks):
            product.write_bytes(b"stale compiled output in consumer")
            source = root / "Cargo.toml"
            os.utime(source, ns=(source.stat().st_atime_ns, clocks["Cargo.toml"]["mtime_ns"] + 1_000_000_000))
            unpack(archive)
            self.assertEqual(product.read_bytes(), b"compiled native release output")
            self.assertEqual(source.stat().st_mtime_ns, clocks["Cargo.toml"]["mtime_ns"])

    def test_library_handoff_rejects_changed_tracked_source(self):
        with handoff() as (root, archive, _, _):
            (root / "Cargo.toml").write_bytes(b"different source at same Git SHA")
            with self.assertRaisesRegex(ValueError, "release source input mismatch"):
                unpack(archive)

    def test_library_handoff_rejects_missing_tracked_source(self):
        with handoff() as (root, archive, _, _):
            (root / "Cargo.toml").unlink()
            with self.assertRaisesRegex(ValueError, "release source input missing"):
                unpack(archive)

    def test_binary_handoff_rejects_changed_shipped_bytes(self):
        with handoff("binary") as (root, archive, product, _):
            product.write_bytes(b"binary that never passed E2E")
            with tarfile.open(archive, "w") as bundle:
                bundle.add(root / "native-release-manifest.json", arcname="native-release-manifest.json")
                bundle.add(product, arcname="target/release/aft")
            with self.assertRaisesRegex(ValueError, "binary checksum mismatch"):
                unpack(archive, "binary")

    def test_post_e2e_verification_rejects_mutation_without_restoring_binary(self):
        with handoff("binary") as (_, archive, product, _):
            product.write_bytes(b"changed while E2E ran")
            with patch("sys.argv", ["native-release-artifact.py", "verify-binary", "--archive", str(archive)]):
                with self.assertRaisesRegex(ValueError, "binary checksum mismatch"):
                    native.main()
            self.assertEqual(product.read_bytes(), b"changed while E2E ran")

    def test_published_binary_checksum_equals_tested_bytes_without_rust(self):
        for target, explicit in (("aarch64-apple-darwin", False), ("x86_64-pc-windows-msvc", True),
                                 ("x86_64-unknown-linux-gnu", True)):
            with self.subTest(target=target), handoff("binary", target, explicit) as (root, archive, product, _):
                tested = product.read_bytes()
                destination = root / "npm/bin" / product.name
                product.unlink()
                with patch.object(native, "output", return_value="a" * 40) as output, \
                        patch.object(native, "facts", side_effect=AssertionError("publication must not run Rust")):
                    native.unpack_published(archive, target, destination, None)
                output.assert_called_once_with("git", "rev-parse", "HEAD")
                self.assertEqual(destination.read_bytes(), tested)
                self.assertEqual(hashlib.sha256(destination.read_bytes()).hexdigest(), hashlib.sha256(tested).hexdigest())
                if target.endswith("windows-msvc"):
                    self.assertEqual(destination.with_name("aft-mxc-launch.exe").read_bytes(), b"compiled MXC launcher")

    def test_published_windows_bundle_rejects_tampered_launcher(self):
        target = "x86_64-pc-windows-msvc"
        with handoff("binary", target, True) as (root, archive, product, _):
            launcher = product.with_name("aft-mxc-launch.exe")
            launcher.write_bytes(b"launcher that did not pass E2E")
            with tarfile.open(archive, "w") as bundle:
                for source in (root / "native-release-manifest.json", product, launcher):
                    bundle.add(source, arcname=source.relative_to(root).as_posix())
            with patch.object(native, "output", return_value="a" * 40):
                with self.assertRaisesRegex(ValueError, "MXC launcher checksum mismatch"):
                    native.unpack_published(archive, target, root / "npm/bin/aft.exe", None)

    def test_publication_rejects_a_different_sha_or_target(self):
        with handoff("binary") as (root, archive, _, _):
            destination = root / "release-assets/aft"
            for sha, target, error in (("c" * 40, "aarch64-apple-darwin", "git_sha"),
                                       ("a" * 40, "x86_64-unknown-linux-gnu", "target")):
                with self.subTest(error=error), patch.object(native, "output", return_value=sha):
                    with self.assertRaisesRegex(ValueError, error):
                        native.unpack_published(archive, target, destination, None)
                    self.assertFalse(destination.exists())

    def test_publication_takes_the_bundle_of_the_named_tested_commit_only(self):
        # The checkout is the tag's merge commit; the bundle names the commit that was tested.
        target = "aarch64-apple-darwin"
        with handoff("binary") as (root, archive, _, _), patch.object(native, "output", return_value="c" * 40):
            destination = root / "release-assets/aft"
            command = ["native-release-artifact.py", "unpack-published", "--target", target,
                       "--archive", str(archive), "--binary", str(destination), "--commit"]
            for commit, error in (("c" * 40, ValueError), ("", SystemExit), ("a" * 12, SystemExit)):
                with self.subTest(commit=commit), patch("sys.argv", [*command, commit]), patch("sys.stderr"):
                    with self.assertRaises(error):
                        native.main()
                    self.assertFalse(destination.exists())
            with patch("sys.argv", [*command, "a" * 40]):
                native.main()
            self.assertTrue(destination.exists())

    def test_publication_rejects_tampered_tested_bundle(self):
        with handoff("binary") as (root, archive, product, _):
            product.write_bytes(b"rebuild that never passed E2E")
            with tarfile.open(archive, "w") as bundle:
                bundle.add(root / "native-release-manifest.json", arcname="native-release-manifest.json")
                bundle.add(product, arcname="target/release/aft")
            destination = root / "npm/bin/aft"
            with patch.object(native, "output", return_value="a" * 40):
                with self.assertRaisesRegex(ValueError, "binary checksum mismatch"):
                    native.unpack_published(archive, "aarch64-apple-darwin", destination, None)
            self.assertFalse(destination.exists())

    def test_publication_preserves_verified_dsym_bytes(self):
        with handoff("binary") as (root, archive, _, _):
            debug = root / "producer-dsym.zip"
            debug.write_bytes(b"debug symbols for the tested executable")
            with patch("sys.argv", ["native-release-artifact.py", "pack-binary", "--archive", str(archive), "--dsym", str(debug)]):
                native.main()
            destination = root / "release-assets/aft-dsym.zip"
            with patch.object(native, "output", return_value="a" * 40):
                native.unpack_published(archive, "aarch64-apple-darwin", root / "release-assets/aft", destination)
            self.assertEqual(destination.read_bytes(), debug.read_bytes())

    def pack_signed(self, archive, signed, output, target="aarch64-apple-darwin"):
        argv = ["native-release-artifact.py", "pack-signed", "--target", target, "--archive", str(archive),
                "--binary", str(signed), "--output", str(output)]
        with patch("sys.argv", argv), patch.object(native, "output", return_value="a" * 40):
            native.main()

    def test_signed_bundle_keeps_the_builds_facts_and_passes_e2e_and_publication(self):
        for target, explicit in (("aarch64-apple-darwin", False), ("x86_64-apple-darwin", True)):
            with self.subTest(target=target), handoff("binary", target, explicit) as (root, archive, product, _):
                debug = root / "producer-dsym.zip"
                debug.write_bytes(b"debug symbols of the build")
                argv = ["native-release-artifact.py", "pack-binary", "--archive", str(archive), "--dsym", str(debug)]
                with patch("sys.argv", argv + (["--target", target] if explicit else [])):
                    native.main()
                before = json.loads((root / "native-release-manifest.json").read_text())
                signed, output = root / "ck-aft", root / "signed/release.tar"
                signed.write_bytes(product.read_bytes() + b" and a signature")
                self.pack_signed(archive, signed, output, target)
                with tarfile.open(output) as bundle:
                    after = json.load(bundle.extractfile("native-release-manifest.json"))
                self.assertEqual(after, {**before, "binary_sha256": native.digest(signed),
                                         "build_binary_sha256": before["binary_sha256"]})
                self.assertEqual(after["rust_version"], "1.99.0")
                self.assertEqual(after["git_sha"], "a" * 40)
                # The E2E job's compiler-aware check and the publication check.
                with patch("sys.argv", ["native-release-artifact.py", "unpack-binary", "--archive", str(output)]
                           + (["--target", target] if explicit else [])):
                    native.main()
                self.assertEqual(product.read_bytes(), signed.read_bytes())
                with patch.object(native, "output", return_value="a" * 40):
                    native.unpack_published(output, target, root / "npm/aft", root / "npm/dsym.zip")
                self.assertEqual((root / "npm/aft").read_bytes(), signed.read_bytes())
                self.assertEqual((root / "npm/dsym.zip").read_bytes(), debug.read_bytes())

    def test_signed_bundle_refuses_foreign_unidentified_or_unchanged_builds(self):
        def edit(root, archive, product, **changes):
            manifest = root / "native-release-manifest.json"
            manifest.write_text(json.dumps({**json.loads(manifest.read_text()), **changes}))
            with tarfile.open(archive, "w") as bundle:
                bundle.add(manifest, arcname=manifest.name)
                bundle.add(product, arcname="target/release/aft")

        for changes, error in (({"git_sha": "c" * 40}, "git_sha"), ({"target": "x86_64-apple-darwin"}, "target"),
                               ({"binary_sha256": "0" * 64}, "binary checksum mismatch"),
                               ({"rust_version": ""}, "does not record its Rust version"),
                               ({}, "signing left the release binary unchanged")):
            with self.subTest(error=error), handoff("binary") as (root, archive, product, _):
                edit(root, archive, product, **changes)
                signed = root / "ck-aft"
                signed.write_bytes(product.read_bytes() + (b" and a signature" if changes else b""))
                with self.assertRaisesRegex(ValueError, error):
                    self.pack_signed(archive, signed, root / "signed/release.tar")
                self.assertFalse((root / "signed/release.tar").exists())

    def test_build_facts_record_the_extra_compiler_flags_without_machine_folders(self):
        variable = "CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS"
        flags = "--remap-path-prefix=/Users/someone/.cargo=/cargo -C target-cpu=native"
        with patch.dict(os.environ, {variable: flags}):
            self.assertEqual(native.target_rustflags("x86_64-apple-darwin"),
                             ["--remap-path-prefix=*=/cargo", "-C", "target-cpu=native"])
            self.assertEqual(native.target_rustflags("aarch64-apple-darwin"), [])
        # A library compiled with other flags must not be linked into this build.
        with handoff() as (_, archive, _, _), \
                patch.dict(os.environ, {"CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS": flags}):
            with self.assertRaisesRegex(ValueError, "target_rustflags"):
                unpack(archive)

    def test_exact_native_release_metadata_is_accepted(self):
        native.validate(facts(), facts())

    def test_changed_sha_profile_target_version_flags_or_compiler_is_rejected(self):
        for key in ("git_sha", "profile", "target", "package_version", "profile_manifest_sha256", "env", "rust_verbose"):
            with self.subTest(key=key):
                changed = {**facts(), key: "changed"}
                with self.assertRaisesRegex(ValueError, key):
                    native.validate(facts(), changed)

    def test_path_traversal_absolute_paths_and_links_are_rejected(self):
        for name, kind in (("../escape", tarfile.REGTYPE), ("/absolute", tarfile.REGTYPE),
                           ("target/release/link", tarfile.SYMTYPE), ("not-a-release-file", tarfile.REGTYPE)):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temp:
                archive = Path(temp) / "bundle.tar"
                with tarfile.open(archive, "w") as bundle:
                    member = tarfile.TarInfo(name)
                    member.type = kind
                    member.linkname = "../../escape" if kind == tarfile.SYMTYPE else ""
                    bundle.addfile(member)
                with self.assertRaises(ValueError):
                    native.safe_extract(archive, Path(temp) / "checkout", ("target", "native-release-manifest.json"))

    def test_existing_checkout_symlink_cannot_redirect_release_extraction(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            checkout = root / "checkout"
            checkout.mkdir()
            outside = root / "outside"
            outside.mkdir()
            (checkout / "target").symlink_to(outside, target_is_directory=True)
            archive = root / "bundle.tar"
            with tarfile.open(archive, "w") as bundle:
                bundle.addfile(tarfile.TarInfo("target/release/aft"))
            with self.assertRaisesRegex(ValueError, "escaped"):
                native.safe_extract(archive, checkout, ("target",))

    def test_regular_native_release_files_extract_without_path_rewriting(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            archive = root / "bundle.tar"
            with tarfile.open(archive, "w") as bundle:
                bundle.addfile(tarfile.TarInfo("target/release/aft"))
            native.safe_extract(archive, root / "checkout", ("target",))
            self.assertTrue((root / "checkout/target/release/aft").is_file())


if __name__ == "__main__":
    unittest.main()
