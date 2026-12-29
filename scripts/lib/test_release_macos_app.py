#!/usr/bin/env python3
"""The macOS installer apps and the switch that selects them."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("workflow_gates", Path(__file__).with_name("workflow-gates.py"))
assert SPEC is not None and SPEC.loader is not None
parser = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(parser)

NOTICE = "THIRD-PARTY-NOTICES.md"
APP = "Agent Foundational Toolkit.app"
APP_ACTION = "./.github/actions/macos-app"
SWITCH_ON = "env.AFT_MACOS_APP == 'true'"
MAC_TARGETS = ("darwin-arm64", "darwin-x64")
TARGETS = (*MAC_TARGETS, "linux-arm64", "linux-x64", "windows-arm64", "windows-x64")
APP_SMOKE = "Check the app's signature, debug symbols and library loading"


def scratch(test: unittest.TestCase) -> Path:
    parent = ROOT / "target/scratch"
    parent.mkdir(parents=True, exist_ok=True)
    folder = tempfile.TemporaryDirectory(prefix="macos-app-", dir=parent)
    test.addCleanup(folder.cleanup)
    # The build folder can be a link, and the scripts print resolved paths.
    return Path(folder.name).resolve()


class WorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.source = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.workflow = parser.parse_workflow(str(ROOT / ".github/workflows/release.yml"))
        self.jobs = self.workflow["jobs"]

    def step(self, job: str, name: str) -> dict:
        return next(step for step in self.jobs[job]["steps"] if step.get("name") == name)

    def test_one_line_switches_every_job(self) -> None:
        self.assertIn(self.workflow["env"]["AFT_MACOS_APP"], ("true", "false"))
        self.assertEqual(self.source.count("  AFT_MACOS_APP: "), 1)
        for job, names in {
            **{f"e2e-{target}": ("Download the signed app", APP_SMOKE, "Upload the tested app") for target in MAC_TARGETS},
            "installer-assets": ("Download the tested macOS app", "Download the tested macOS x64 app"),
        }.items():
            for name in names:
                with self.subTest(job=job, step=name):
                    self.assertEqual(self.step(job, name)["if"], SWITCH_ON)
        self.assertIn('--macos-app "$AFT_MACOS_APP"', self.step("installer-assets", "Assemble and verify installer release assets")["run"])
        # The rehearsal shows that the app can be made before anyone turns it on.
        self.assertNotIn("AFT_MACOS_APP", json.dumps(self.jobs["rehearse-macos-app"]))

    def test_the_shared_step_is_pinned_in_one_place(self) -> None:
        users = [path.relative_to(ROOT).as_posix() for path in sorted((ROOT / ".github").rglob("*.y*ml"))
                 for _ in range(path.read_text(encoding="utf-8").count("/macos-module-app@"))]
        self.assertEqual(users, [".github/actions/macos-app/action.yml"])
        [step] = parser.parse_workflow(str(ROOT / APP_ACTION / "action.yml"))["runs"]["steps"]
        self.assertRegex(step["uses"], r"^cortexkit/commons/\.github/actions/macos-module-app@[0-9a-f]{40}$")
        self.assertTrue(step["uses"].endswith("@7496e7d39c2d47b0b9532eefeb94333fb994ec15"))
        self.assertEqual(step["with"]["module-id"], "aft")
        self.assertEqual(step["with"]["entitlements"], "scripts/ck-aft.entitlements.plist")

    def test_the_rehearsal_makes_the_release_app_without_a_certificate(self) -> None:
        rehearsal = self.jobs["rehearse-macos-app"]
        self.assertNotIn("secrets.", json.dumps(rehearsal))
        self.assertIn("workflow_dispatch", rehearsal["if"])
        self.assertNotIn("push", rehearsal["if"])
        self.assertIn("needs.build-macos.outputs.darwin_arm64_hold_granted == 'true' ||", rehearsal["if"])
        self.assertIn("needs.build-macos.outputs.darwin_x64_hold_granted == 'true'", rehearsal["if"])
        for step in rehearsal["steps"]:
            self.assertEqual(step["if"], "matrix.built == 'true'")

        making = self.step("rehearse-macos-app", "Make the app")
        release = self.step("sign-macos", "Make, sign and notarize the app")
        self.assertEqual(making["with"].pop("identity"), "ad-hoc")
        shared = {key: value for key, value in release["with"].items() if not key.startswith("api-")}
        self.assertEqual(making["with"], shared)
        checking = self.step("rehearse-macos-app", "Check the app's finished ZIP")
        release_check = self.step("sign-macos", "Check the app's finished ZIP")
        self.assertEqual((checking["with"].pop("team-id"), release_check["with"].pop("team-id")), ("ad-hoc", "5R5846NBPW"))
        self.assertEqual(checking["with"], release_check["with"])
        for step in (making, release, checking, release_check):
            self.assertEqual(step["uses"], APP_ACTION)

    def test_the_app_carries_the_same_notices_as_the_bare_program(self) -> None:
        for job in ("sign-macos", "rehearse-macos-app"):
            matrix = self.jobs[job]["strategy"]["matrix"]["include"]
            self.assertEqual([entry["arch"] for entry in matrix], ["arm64", "x64"])
            step = self.step(job, "Generate the app's notices")
            self.assertEqual(step["with"]["output"], f"app-notices/{NOTICE}")
            self.assertEqual(step["with"]["target"], "${{ matrix.target }}")
            self.assertEqual(step["env"], {"RUSTUP_TOOLCHAIN": "${{ matrix.rust }}"})
            install = self.step(job, "Install the shipped Rust version for the app's notices")
            self.assertEqual(install["env"], {"RUST_VERSION": "${{ matrix.rust }}"})
            for entry, label in zip(matrix, ("ARM64", "x64")):
                with self.subTest(job=job, arch=entry["arch"]):
                    bare = self.step("installer-assets", f"Generate macOS {label} notices")
                    self.assertEqual(bare["with"]["output"], f"release-notices/darwin-{entry['arch']}/{NOTICE}")
                    self.assertEqual(step["uses"], bare["uses"])
                    self.assertEqual({**step["with"], "target": entry["target"], "output": bare["with"]["output"]}, bare["with"])
                    self.assertEqual(entry["rust"], bare["env"]["RUSTUP_TOOLCHAIN"])

    def test_only_the_app_that_passed_e2e_reaches_the_installer_assets(self) -> None:
        for target, triple, label in zip(MAC_TARGETS, ("aarch64-apple-darwin", "x86_64-apple-darwin"), ("", " x64")):
            job = f"e2e-{target}"
            with self.subTest(job=job):
                self.assertIn(job, self.jobs["installer-assets"]["needs"])
                names = [step.get("name") for step in self.jobs[job]["steps"]]
                self.assertLess(names.index("Download the signed app"), names.index(APP_SMOKE))
                self.assertLess(names.index(APP_SMOKE), names.index("Upload the tested app"))
                check = self.step(job, APP_SMOKE)["run"]
                self.assertIn(f"shasum -a 256 -c ck-aft-{target}.zip.sha256", check)
                self.assertIn(f"release-macos-app.sh check {triple}", check)
                self.assertEqual("ck_aft_smoke_onnx" in check, target == "darwin-arm64")
                upload = self.step(job, "Upload the tested app")["with"]
                download = self.step("installer-assets", f"Download the tested macOS{label} app")["with"]
                self.assertEqual(download["name"], upload["name"])
                self.assertEqual(download["path"], f"${{{{ runner.temp }}}}/tested-app-{target}")

    @unittest.skipUnless(shutil.which("zip") and shutil.which("shasum"), "requires zip and shasum")
    def test_the_switch_replaces_both_macos_zips_and_no_others(self) -> None:
        work = scratch(self)
        for target in TARGETS:
            (work / "release-notices" / target).mkdir(parents=True)
            (work / "release-notices" / target / NOTICE).write_text(f"{target} notices")
        (work / "release-assets").mkdir()
        for name in ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-arm64.exe", "win32-x64.exe"):
            (work / f"release-assets/aft-{name}").write_bytes(b"program")
        for arch in ("arm64", "x64"):
            (work / f"artifacts/win32-{arch}").mkdir(parents=True)
            (work / f"artifacts/win32-{arch}/aft-mxc-launch.exe").write_bytes(b"launcher")
        for target in MAC_TARGETS:
            tested = work / f"runner/tested-app-{target}"
            tested.mkdir(parents=True)
            (tested / f"ck-aft-{target}.zip").write_bytes(f"the tested {target} app".encode())
            (tested / f"ck-aft-{target}.zip.sha256").write_bytes(f"the tested {target} checksum".encode())
        run = self.step("installer-assets", "Package alpha distribution zips")["run"]
        for switch in ("true", "false"):
            with self.subTest(switch=switch):
                shutil.rmtree(work / "installer-assets", ignore_errors=True)
                result = subprocess.run(["bash", "-e", "-c", run], cwd=work, capture_output=True, text=True,
                                        env={**os.environ, "AFT_MACOS_APP": switch, "RUNNER_TEMP": str(work / "runner")})
                self.assertEqual(result.returncode, 0, result.stderr)
                made = work / "installer-assets"
                self.assertEqual({path.name for path in made.iterdir()},
                                 {f"ck-aft-{target}.zip{suffix}" for target in TARGETS for suffix in ("", ".sha256")})
                for target in MAC_TARGETS:
                    for suffix in ("", ".sha256"):
                        name = f"ck-aft-{target}.zip{suffix}"
                        same = (made / name).read_bytes() == (work / f"runner/tested-app-{target}" / name).read_bytes()
                        self.assertEqual(same, switch == "true", name)
                bare_targets = ("linux-arm64", "linux-x64") if switch == "true" else (*MAC_TARGETS, "linux-arm64", "linux-x64")
                for target in bare_targets:
                    with zipfile.ZipFile(made / f"ck-aft-{target}.zip") as archive:
                        self.assertCountEqual(archive.namelist(), ["ck-aft", NOTICE])


@unittest.skipIf(os.name == "nt", "the program is stood in for by a shell script")
class InstallerAssetTests(unittest.TestCase):
    PROGRAM = "Contents/MacOS/ck-aft"
    FILES = ("Contents/Info.plist", PROGRAM, "Contents/Resources/CortexKit.icns", f"Contents/Resources/{NOTICE}",
             "Contents/_CodeSignature/CodeResources", "Contents/CodeResources")
    FOLDERS = ("", "Contents/", "Contents/MacOS/", "Contents/Resources/", "Contents/_CodeSignature/")

    def setUp(self) -> None:
        self.work = scratch(self)
        self.assets, self.output = self.work / "installer-assets", self.work / "release-assets"
        self.assets.mkdir()
        self.output.mkdir()
        program = self.output / "aft-linux-x64"
        formats = json.dumps({"stores": {"aft.db": 1, "backup_meta": 1, "bash_task": 1}})
        program.write_text("#!/bin/sh\ncase \"$1\" in\n--version) echo 'aft 9.9.9' ;;\n"
                           f"--causes) cat '{ROOT}/causes-aft.json' ;;\n*) echo '{formats}' ;;\nesac\n")
        program.chmod(0o755)
        for target in TARGETS:
            self.write_bare(target)

    def write_zip(self, target: str, entries: list[tuple[str, bytes, int]]) -> None:
        path = self.assets / f"ck-aft-{target}.zip"
        with zipfile.ZipFile(path, "w") as archive:
            for name, content, mode in entries:
                member = zipfile.ZipInfo(name)
                member.external_attr = mode << 16
                archive.writestr(member, content)
        path.with_suffix(".zip.sha256").write_text(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")

    def write_bare(self, target: str) -> None:
        windows = target.startswith("windows-")
        names = ("ck-aft.exe", "aft-mxc-launch.exe") if windows else ("ck-aft",)
        self.write_zip(target, [*((name, b"program", 0o100755) for name in names), (NOTICE, f"{target} notices".encode(), 0o100644)])

    def app(self, target: str) -> list[tuple[str, bytes, int]]:
        """The entries in the order and with the modes that Apple's ditto writes."""
        folders = [(f"{APP}/{name}", b"", 0o040755) for name in self.FOLDERS]
        contents = {self.PROGRAM: b"program", f"Contents/Resources/{NOTICE}": f"{target} notices".encode()}
        return folders + [(f"{APP}/{name}", contents.get(name, b"content"), 0o100755 if name == self.PROGRAM else 0o100644)
                          for name in self.FILES]

    def assemble(self, *switch: str) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, ROOT / "scripts/release-installer-assets.py", "assemble", self.assets, self.output,
                               "--tag", "v9.9.9", *switch], capture_output=True, text=True)

    def assert_refused(self, reason: str, *switch: str) -> None:
        result = self.assemble(*switch)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(reason, result.stderr)
        self.assertEqual(list(self.output.glob("ck-aft-*")), [])

    def test_the_switch_decides_which_form_is_accepted(self) -> None:
        for switch in ((), ("--macos-app", "false")):
            self.assertEqual(self.assemble(*switch).returncode, 0)
        for path in self.output.glob("ck-aft-*"):
            path.unlink()
        self.assert_refused("expected one app folder and nothing beside it", "--macos-app", "true")

        for target in MAC_TARGETS:
            self.write_zip(target, self.app(target))
            for switch in ((), ("--macos-app", "false")):
                self.assert_refused(f"ck-aft-{target}.zip: expected only nonempty files at the ZIP root: {NOTICE} and ck-aft", *switch)
            other, = set(MAC_TARGETS) - {target}
            self.assert_refused(f"ck-aft-{other}.zip: expected one app folder and nothing beside it", "--macos-app", "true")
            self.write_bare(target)
        for target in MAC_TARGETS:
            self.write_zip(target, self.app(target))
        result = self.assemble("--macos-app", "true")
        self.assertEqual(result.returncode, 0, result.stderr)
        for target in MAC_TARGETS:
            self.assertEqual((self.output / f"THIRD-PARTY-NOTICES-{target}.md").read_bytes(), f"{target} notices".encode())
        for path in self.assets.iterdir():
            self.assertEqual((self.output / path.name).read_bytes(), path.read_bytes())

    def test_no_other_platform_can_ship_an_app(self) -> None:
        for target in MAC_TARGETS:
            self.write_zip(target, self.app(target))
        for target in set(TARGETS) - set(MAC_TARGETS):
            with self.subTest(target=target):
                self.write_zip(target, self.app(target))
                self.assert_refused(f"ck-aft-{target}.zip: expected only nonempty files at the ZIP root", "--macos-app", "true")
                self.write_bare(target)

    def test_an_incomplete_or_changed_app_is_refused(self) -> None:
        for target in MAC_TARGETS:
            self.write_zip(target, self.app(target))
        for target in MAC_TARGETS:
            self.assert_app_defects_refused(target)
            self.write_zip(target, self.app(target))

    def assert_app_defects_refused(self, target: str) -> None:
        app = self.app(target)

        def without(name: str) -> list[tuple[str, bytes, int]]:
            return [entry for entry in app if entry[0] != f"{APP}/{name}"]

        program = f"{APP}/{self.PROGRAM}"
        files = "expected only these nonempty files in Agent Foundational Toolkit.app"
        cases = {
            "program beside the app": ([*app, ("ck-aft", b"program", 0o100755)], "expected one app folder and nothing beside it"),
            "no notarization ticket": (without("Contents/CodeResources"), files),
            "no notices": (without(f"Contents/Resources/{NOTICE}"), files),
            "extra file": ([*app, (f"{APP}/Contents/MacOS/helper", b"program", 0o100755)], files),
            "extra folder": ([*app, (f"{APP}/Contents/Frameworks/", b"", 0o040755)], files),
            "repeated file": ([*app, (program, b"other", 0o100755)], files),
            "empty file": ([*without("Contents/Info.plist"), (f"{APP}/Contents/Info.plist", b"", 0o100644)], files),
            "program is a link": ([*without(self.PROGRAM), (program, b"/bin/sh", 0o120755)], files),
            "program can't start": ([*without(self.PROGRAM), (program, b"program", 0o100644)], "must be executable"),
        }
        for name, (entries, reason) in cases.items():
            with self.subTest(target=target, case=name):
                self.write_zip(target, entries)
                self.assert_refused(f"ck-aft-{target}.zip: {reason}" if reason != "must be executable" else reason,
                                    "--macos-app", "true")

    def test_the_npm_package_gets_the_same_notices_from_both_forms(self) -> None:
        packages = self.work / "checkout/packages/npm"
        for platform in ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-arm64", "win32-x64"):
            (packages / platform).mkdir(parents=True)
        script = self.work / "checkout/scripts/stage-npm-notices.py"
        script.parent.mkdir()
        shutil.copy(ROOT / "scripts/stage-npm-notices.py", script)
        (self.work / "checkout/LICENSE").write_text("license")

        def stage() -> subprocess.CompletedProcess:
            return subprocess.run([sys.executable, script, self.assets], capture_output=True, text=True)

        for form in ("bare", "app"):
            with self.subTest(form=form):
                for target in MAC_TARGETS:
                    if form == "app":
                        self.write_zip(target, self.app(target))
                    (packages / target / NOTICE).unlink(missing_ok=True)
                result = stage()
                self.assertEqual(result.returncode, 0, result.stderr)
                for target in MAC_TARGETS:
                    self.assertEqual((packages / target / NOTICE).read_bytes(), f"{target} notices".encode())
        for target in MAC_TARGETS:
            self.write_zip(target, [*self.app(target), (NOTICE, b"other notices", 0o100644)])
            result = stage()
            self.assertEqual(result.returncode, 1, result)
            self.assertIn(f"ck-aft-{target}.zip has more than one THIRD-PARTY-NOTICES.md", result.stderr)
            self.write_zip(target, self.app(target))


@unittest.skipIf(os.name == "nt", "the scripts run on macOS and Linux")
class ScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.work = scratch(self)

    def test_the_app_gets_the_tags_version_or_in_a_rehearsal_the_programs(self) -> None:
        for target in ("aarch64-apple-darwin", "x86_64-apple-darwin"):
            self.check_program_unpacking(target)

    def check_program_unpacking(self, target: str) -> None:
        native = runpy.run_path(str(ROOT / "scripts/native-release-artifact.py"))
        work = self.work / target
        stage = work / "stage"
        member = "target/release/aft" if target.startswith("aarch64") else f"target/{target}/release/aft"
        program = stage / member
        program.parent.mkdir(parents=True)
        program.write_text("#!/bin/sh\necho 'aft 9.9.9-rc.1'\n")
        program.chmod(0o755)
        dsym = stage / "native-release-dsym.zip"
        dsym.write_bytes(b"debug symbols")
        (stage / "native-release-manifest.json").write_text(json.dumps({
            "schema": 1, "git_sha": native["output"]("git", "rev-parse", "HEAD"), "profile": "release", "kind": "binary",
            "target": target, "profile_manifest_sha256": native["manifest_digest"](),
            "binary_sha256": native["digest"](program), "dsym_sha256": native["digest"](dsym),
        }))
        bundle = work / "release.tar"
        with tarfile.open(bundle, "w") as archive:
            for name in ("native-release-manifest.json", member, "native-release-dsym.zip"):
                archive.add(stage / name, arcname=name)
        for event, ref, version in (("push", "v1.2.3", "1.2.3"), ("workflow_dispatch", "main", "9.9.9-rc.1")):
            with self.subTest(target=target, event=event):
                folder, outputs = work / event, work / f"{event}.outputs"
                result = subprocess.run(
                    ["bash", ROOT / "scripts/release-macos-app.sh", "program", target, bundle, folder], capture_output=True, text=True,
                    env={**os.environ, "GITHUB_EVENT_NAME": event, "GITHUB_REF_NAME": ref, "GITHUB_OUTPUT": str(outputs)},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(outputs.read_text(), f"program={folder}/ck-aft\nversion={version}\n")
                self.assertEqual((folder / "ck-aft").read_bytes(), program.read_bytes())
                self.assertEqual((folder / "dsym.zip").read_bytes(), dsym.read_bytes())

    def test_an_installed_program_is_recognised_as_part_of_its_app(self) -> None:
        program = self.work / APP / "Contents/MacOS/ck-aft"
        program.parent.mkdir(parents=True)
        program.touch()
        bare = self.work / "ck-aft"
        bare.touch()
        link = self.work / "bin/ck-aft"
        link.parent.mkdir()
        link.symlink_to(program)
        library = ROOT / "scripts/lib/ck-aft-signature.sh"
        script = 'source "$1"; whole="$(ck_aft_whole "$2")"; echo "$whole"; ck_aft_program "$whole"; ck_aft_expected_identifier "$whole"'
        app = (str(self.work / APP), str(program), "io.cortexkit.code-tools")
        for path, expected in ((self.work / APP, app), (program, app), (link, app), (bare, (str(bare), str(bare), "ck-aft"))):
            with self.subTest(path=path):
                result = subprocess.run(["bash", "-eu", "-c", script, "test", library, path], capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), list(expected))


if __name__ == "__main__":
    unittest.main()
