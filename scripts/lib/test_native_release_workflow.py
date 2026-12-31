#!/usr/bin/env python3
"""Keep landing CI fast and publication bound to shipped-profile E2E artifacts."""

from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta, timezone
import fnmatch
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import time
import tomllib
import unittest
from unittest import mock
from zipfile import ZipFile

from release_retry import VERSION_FILE_NAMES


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("workflow_gates", Path(__file__).with_name("workflow-gates.py"))
assert SPEC is not None and SPEC.loader is not None
parser = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(parser)

COVERED = {
    "darwin-arm64": ("aarch64-apple-darwin", "scripts/lib/shipped_aft_smoke.py shipped", "target/release/aft"),
    "win32-x64": ("x86_64-pc-windows-msvc", "scripts/lib/shipped_aft_smoke.py shipped", "target/x86_64-pc-windows-msvc/release/aft.exe"),
    "linux-x64": ("x86_64-unknown-linux-gnu", "scripts/lib/shipped_aft_smoke.py shipped",  "target/x86_64-unknown-linux-gnu/release/aft"),
}
PLATFORMS = ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-arm64", "win32-x64")
TAG_PUBLISH_GUARD = "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
RELEASE_CRATES = ("aft-tokenizer", "aft-secret-rules", "aft-store", "aft-base", "aft-compress", "aft-net", "aft-db", "aft-parse", "aft-edit", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install", "aft-engine", "aft-tools", "aft-subc", "agent-file-tools")
REHEARSAL_VERSION = "0.63.5-rehearsal.1.1"
BUILD_GUARD = "github.event_name != 'push' && !inputs.rehearse_publishing"
REHEARSE_PUBLISHING = "github.event_name == 'workflow_dispatch' && inputs.rehearse_publishing"
PUBLISH_JOBS = ("publish-crates", "github-release", "publish-npm")
TESTED_COMMIT = "${{ needs.tested-run.outputs.commit }}"
FROM_TESTED_RUN = {"run-id": "${{ needs.tested-run.outputs.run_id }}", "github-token": "${{ github.token }}"}


def needed_artifacts(commit):
    """The files that release-tested-run.py wants a run to have."""
    spec = importlib.util.spec_from_file_location("release_tested_run", ROOT / "scripts/release-tested-run.py")
    script = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(script)
    return script.needed_artifacts(commit)


def publish_job_condition(name):
    """A tag needs the CI gate; a rehearsal of publishing has none. Both need the tested build."""
    release = "needs.github-release.result == 'success' && " if name == "publish-npm" else ""
    return ("!cancelled() && needs.tested-run.result == 'success' && needs.build-js-packages.result == 'success' && "
            f"{release}(({TAG_PUBLISH_GUARD} && needs.gate.result == 'success') || ({REHEARSE_PUBLISHING}))")


def holds(condition, *, event, ref="refs/heads/main", rehearse=False, results=None):
    """Evaluate the small part of GitHub's expression language that release.yml's conditions use."""
    results = results or {}
    text = re.sub(r"needs\.([\w-]+)\.result", lambda m: repr(results.get(m[1], "skipped")), condition)
    # A job that ran set its outputs; a skipped one has none.
    text = re.sub(r"needs\.([\w-]+)\.outputs\.\w+", lambda m: repr("true" if results.get(m[1]) == "success" else ""), text)
    for name, value in (("github.event_name", event), ("github.ref", ref), ("inputs.rehearse_publishing", rehearse)):
        text = text.replace(name, repr(value))
    text = re.sub(r"!(?!=)", " not ", text.replace("&&", " and ").replace("||", " or "))
    names = {"startsWith": str.startswith, "cancelled": lambda: False,
             "success": lambda: all(result == "success" for result in results.values())}
    return bool(eval(text, {"__builtins__": {}}, names))


def jobs_that_run(jobs, failed=(), **run):
    """The jobs that GitHub starts for an event, if every job succeeds except the failed ones."""
    results = {}
    while len(results) < len(jobs):
        for name, job in jobs.items():
            needs = [job["needs"]] if isinstance(job.get("needs"), str) else job.get("needs", [])
            if name in results or not set(needs) <= set(results):
                continue
            condition = job.get("if", "success()")
            # Without a status function, GitHub first asks for the success of every needed job.
            if not re.search(r"\b(?:success|cancelled|always|failure)\(\)", condition):
                condition = f"success() && ({condition})"
            started = holds(condition, results={need: results[need] for need in needs}, **run)
            results[name] = "skipped" if not started else "failure" if name in failed else "success"
    return {name for name, result in results.items() if result != "skipped"}


def release_steps(job):
    steps = []
    for step in job.get("steps", []):
        action = step.get("uses", "")
        if action in ("./.github/actions/release-darwin-arm64", "./.github/actions/release-darwin-x64"):
            steps.extend(parser.parse_workflow(str(ROOT / action / "action.yml"))["runs"]["steps"])
        else:
            steps.append(step)
    return steps


def commands(job):
    return "\n".join(step.get("run", "") for step in release_steps(job))


def inline_python(job, name):
    run = next(step["run"] for step in job["steps"] if step.get("name") == name)
    lines = run.strip().splitlines()
    assert lines[0] == "python3 - <<'PY'" and lines[-1] == "PY", name
    # The lightweight workflow parser strips block-scalar indentation. Preserve
    # the real Python indentation when executing the workflow's inline scripts.
    source = (ROOT / ".github/workflows/release.yml").read_text()
    block = re.search(
        rf"(?ms)^      - name: {re.escape(name)}\n.*?^          python3 - <<'PY'\n(.*?)^          PY$",
        source,
    )
    assert block is not None, name
    return compile(textwrap.dedent(block[1]), f"release.yml: {name}", "exec")


def write_rehearsal_crate(path, pin=f"={REHEARSAL_VERSION}"):
    if not path.name.startswith("agent-file-tools-"):
        path.write_bytes(b"crate")
        return
    contents = f'[dependencies.aft-engine]\nversion = "{pin}"\n'.encode()
    with tarfile.open(path, "w:gz") as archive:
        member = tarfile.TarInfo(f"{path.stem}/Cargo.toml")
        member.size = len(contents)
        archive.addfile(member, io.BytesIO(contents))


class GlibcFloorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("check_glibc_floor", ROOT / "scripts/check-glibc-floor.py")
        assert spec is not None and spec.loader is not None
        cls.script = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.script)

    def check_binary(self, *imports, native_ci=False, binding="GLOBAL"):
        readelf_output = "\n".join(
            f"  {i}: 0000000000000000 0 FUNC {binding} DEFAULT UND {name} ({i})"
            for i, name in enumerate(imports, 1)
        )
        readelf_output += "\n  99: 0000000000000100 8 FUNC GLOBAL DEFAULT 12 defined@@GLIBC_2.99\n"
        stderr = io.StringIO()
        with mock.patch("subprocess.check_output", return_value=readelf_output) as readelf:
            with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                result = self.script.check(Path("aft"), native_ci=native_ci)
        readelf.assert_called_once_with(["readelf", "--dyn-syms", "--wide", "aft"], text=True)
        return result, stderr.getvalue()

    def test_release_accepts_the_floor_and_older_patch_versions(self):
        self.assertEqual(self.check_binary("old@GLIBC_2.2.5", "floor@GLIBC_2.23"), (True, ""))

    def test_release_rejects_all_later_imports_and_unknown_versions(self):
        offenders = ("next@GLIBC_2.24", "future@GLIBC_2.100", "internal@GLIBC_PRIVATE")
        passed, error = self.check_binary("floor@GLIBC_2.23", *offenders)
        self.assertFalse(passed)
        for requirement in offenders:
            self.assertIn(requirement, error)

    def test_native_ci_exempts_only_reviewed_symbol_versions(self):
        start = "__libc_start_main@GLIBC_2.34"
        self.assertEqual(self.check_binary(start, native_ci=True), (True, ""))
        self.assertFalse(self.check_binary(start)[0])
        offenders = ("renameat2@GLIBC_2.28", "memfd_create@GLIBC_2.27", "__libc_start_main@GLIBC_2.35")
        passed, error = self.check_binary(start, *offenders, native_ci=True)
        self.assertFalse(passed)
        for requirement in offenders:
            self.assertIn(requirement, error)
        self.assertNotIn(start, error)
        self.assertIn("Use a raw syscall", error)

    def test_native_ci_does_not_exempt_strong_references_to_optional_wrappers(self):
        statx = "statx@GLIBC_2.28"
        self.assertEqual(self.check_binary(statx, native_ci=True, binding="WEAK"), (True, ""))
        self.assertFalse(self.check_binary(statx, binding="WEAK")[0])
        passed, error = self.check_binary(statx, native_ci=True)
        self.assertFalse(passed)
        self.assertIn(statx, error)

    def test_missing_imports_or_readelf_failure_cannot_pass(self):
        passed, error = self.check_binary()
        self.assertFalse(passed)
        self.assertIn("no required GLIBC versions", error)
        with mock.patch("subprocess.check_output", side_effect=subprocess.CalledProcessError(1, "readelf")):
            with redirect_stderr(io.StringIO()) as stderr:
                self.assertFalse(self.script.check(Path("aft"), native_ci=False))
        self.assertIn("cannot inspect dynamic symbols", stderr.getvalue())


class WindowsCrtTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("check_windows_crt", ROOT / "scripts/check-windows-crt.py")
        assert spec is not None and spec.loader is not None
        cls.script = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.script)

    def check_binary(self, **mock_options):
        binary, tool = Path("aft.exe"), Path("llvm-readobj")
        stdout, stderr = io.StringIO(), io.StringIO()
        with mock.patch("subprocess.check_output", **mock_options) as readobj:
            with redirect_stdout(stdout), redirect_stderr(stderr):
                result = self.script.check(binary, tool)
        readobj.assert_called_once_with([tool, "--coff-imports", binary], text=True)
        return result, stdout.getvalue(), stderr.getvalue()

    def test_allows_windows_system_and_ucrt_imports(self):
        imports = "Import {\n  Name: KERNEL32.dll\n}\nImport {\n  Name: api-ms-win-crt-runtime-l1-1-0.dll\n}"
        passed, output, error = self.check_binary(return_value=imports)
        self.assertTrue(passed)
        self.assertIn("api-ms-win-crt-runtime-l1-1-0.dll", output)
        self.assertEqual(error, "")

    def test_rejects_regular_and_delay_loaded_redistributable_imports(self):
        imports = "Import {\n  Name: VCRUNTIME140_1.dll\n}\nDelayImport {\n  Name: mSvCp140_ATOMIC_WAIT.DLL\n}"
        passed, _, error = self.check_binary(return_value=imports)
        self.assertFalse(passed)
        self.assertIn("VCRUNTIME140_1.dll", error)
        self.assertIn("mSvCp140_ATOMIC_WAIT.DLL", error)

    def test_missing_imports_or_inspector_failure_cannot_pass(self):
        passed, _, error = self.check_binary(return_value="File: aft.exe\nFormat: COFF-x86-64\n")
        self.assertFalse(passed)
        self.assertIn("no DLL imports found", error)
        passed, _, error = self.check_binary(side_effect=subprocess.CalledProcessError(1, "llvm-readobj"))
        self.assertFalse(passed)
        self.assertIn("cannot inspect DLL imports", error)

    @unittest.skipIf(os.name == "nt", "the inspector fixtures use executable shebang scripts")
    def test_cli_enforces_imports_reported_by_readobj(self):
        scratch = ROOT / "target"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as temporary:
            root = Path(temporary)
            toolchain = root / "sysroot" / "lib" / "rustlib" / "test-host"
            readobj = toolchain / "bin" / "llvm-readobj"
            readobj.parent.mkdir(parents=True)
            rustc = root / "rustc"
            rustc.write_text(
                "#!/usr/bin/env python3\nimport sys\n"
                'assert sys.argv[1:] == ["--print", "target-libdir"]\n'
                f"print({str(toolchain / 'lib')!r})\n",
                encoding="utf-8",
            )
            readobj.write_text(
                "#!/usr/bin/env python3\nimport os, sys\n"
                'assert sys.argv[1:] == ["--coff-imports", "aft.exe"]\n'
                'sys.stdout.write(os.environ["AFT_TEST_COFF_IMPORTS"])\n',
                encoding="utf-8",
            )
            for stub in (rustc, readobj):
                stub.chmod(0o755)

            for imports, exit_code, message in (
                ("Import {\n  Name: VCRUNTIME140.dll\n}\n", 1, "VCRUNTIME140.dll"),
                ("DelayImport {\n  Name: MSVCP140.dll\n}\n", 1, "MSVCP140.dll"),
                ("Import {\n  Name: vcomp140.dll\n}\n", 1, "vcomp140.dll"),
                ("Import {\n  Name: VCRUNTIME140_1D.dll\n}\n", 1, "VCRUNTIME140_1D.dll"),
                ("DelayImport {\n  Name: MSVCP140D.dll\n}\n", 1, "MSVCP140D.dll"),
                ("DelayImport {\n  Name: ucrtbased.dll\n}\n", 1, "ucrtbased.dll"),
                ("Import {\n  Name: ucrtbase.dll\n}\n", 0, "DLL imports:"),
                ("Import {\n  Name: api-ms-win-crt-runtime-l1-1-0.dll\n}\n", 0, "DLL imports:"),
                ("", 1, "no DLL imports found"),
            ):
                with self.subTest(imports=imports):
                    result = subprocess.run(
                        [sys.executable, ROOT / "scripts/check-windows-crt.py", "aft.exe"],
                        env=dict(os.environ, PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                                 AFT_TEST_COFF_IMPORTS=imports),
                        capture_output=True, text=True, check=False,
                    )
                    self.assertEqual(result.returncode, exit_code, result.stderr)
                    self.assertIn(message, result.stderr if exit_code else result.stdout)


class NarliHoldScriptTests(unittest.TestCase):
    def setUp(self):
        pwsh = shutil.which("pwsh")
        if pwsh is None:
            self.skipTest("pwsh is not installed; the narli hold tests need PowerShell")
        self.pwsh = pwsh
        self.env = dict(os.environ, GITHUB_RUN_ID="1234", GITHUB_JOB="build-win32-x64", NO_COLOR="1")
        self.owner = "aft-release-1234-build-win32-x64"
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.hold_path = root / "hold.json"
        self.grant_path = root / "granted.json"

    def command(self, phase, wait_seconds):
        return [
            self.pwsh, "-NoProfile", "-NonInteractive", "-File", str(ROOT / "scripts/ci/narli-hold.ps1"),
            "-Phase", phase, "-HoldPath", str(self.hold_path), "-GrantPath", str(self.grant_path),
            "-WaitSeconds", str(wait_seconds),
        ]

    def run_script(self, phase):
        result = subprocess.run(
            self.command(phase, 1), env=self.env, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True, timeout=60,
        )
        return result.returncode, result.stdout

    def acquire_with_grant(self, padding=""):
        # Allow a full 15-second poll interval after publishing the grant.
        with subprocess.Popen(
            self.command("acquire", 20), env=self.env, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True,
        ) as process:
            try:
                # This bounds a hang, not PowerShell's start-up: on a hosted runner
                # the first pwsh launches have taken 10-12 s to reach the script.
                deadline = time.monotonic() + 60
                while not self.hold_path.exists():
                    if process.poll() is not None:
                        output, _ = process.communicate()
                        self.fail(f"Hold script exited without publishing hold.json:\n{output}")
                    if time.monotonic() >= deadline:
                        self.fail("Hold script did not publish hold.json within 60 seconds")
                    time.sleep(0.02)
                hold = json.loads(self.hold_path.read_text(encoding="utf-8"))
                observed_at = datetime.now(timezone.utc)
                staged = self.grant_path.with_suffix(".tmp")
                staged.write_text(padding + json.dumps(hold), encoding="utf-8")
                staged.replace(self.grant_path)
                output, _ = process.communicate(timeout=25)
                return hold, observed_at, process.returncode, output
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate()

    def record(self, owner):
        expiry = datetime.now(timezone.utc) + timedelta(hours=2)
        return json.dumps({"owner": owner, "expires_at": expiry.isoformat(timespec="seconds").replace("+00:00", "Z")})

    def assert_grant_timeout(self, code, output):
        self.assertNotEqual(code, 0, output)
        self.assertIn("Timed out waiting for MOTOR grant", output)
        self.assertIn(str(self.grant_path), output)
        self.assertIn(str(self.hold_path), output)
        self.assertNotIn("MOTOR hold granted", output)

    def test_accepts_matching_grant_and_publishes_three_hour_utc_hold(self):
        started_at = datetime.now(timezone.utc)
        hold, observed_at, code, output = self.acquire_with_grant()
        self.assertEqual(code, 0, output)
        self.assertRegex(output, rf"MOTOR hold granted for {self.owner} after \d+ seconds\.")
        self.assertEqual(set(hold), {"owner", "expires_at"})
        self.assertEqual(hold["owner"], self.owner)
        self.assertTrue(hold["expires_at"].endswith("Z"))
        expiry = datetime.fromisoformat(hold["expires_at"])
        self.assertGreaterEqual(expiry, started_at + timedelta(hours=3, seconds=-1))
        self.assertLessEqual(expiry, observed_at + timedelta(hours=3))

    def test_ignores_grant_with_same_owner_and_stale_expiry(self):
        self.grant_path.write_text(self.record(self.owner), encoding="utf-8")
        self.assert_grant_timeout(*self.run_script("acquire"))

    def test_ignores_malformed_grant(self):
        self.grant_path.write_text('{"owner":', encoding="utf-8")
        self.assert_grant_timeout(*self.run_script("acquire"))

    def test_ignores_oversized_grant_even_if_owner_and_expiry_match(self):
        _, _, code, output = self.acquire_with_grant(padding=" " * 4097)
        self.assert_grant_timeout(code, output)

    def test_acquire_does_not_overwrite_an_existing_hold(self):
        contents = self.record("another-job").encode()
        self.hold_path.write_bytes(contents)
        code, output = self.run_script("acquire")
        self.assertNotEqual(code, 0, output)
        self.assertEqual(self.hold_path.read_bytes(), contents)
        self.assertNotIn("Waiting up to", output)

    def test_release_deletes_our_hold(self):
        self.hold_path.write_text(self.record(self.owner), encoding="utf-8")
        code, output = self.run_script("release")
        self.assertEqual(code, 0, output)
        self.assertFalse(self.hold_path.exists())

    def test_release_leaves_another_owners_hold_alone(self):
        contents = self.record("another-job").encode()
        self.hold_path.write_bytes(contents)
        code, output = self.run_script("release")
        self.assertEqual(code, 0, output)
        self.assertEqual(self.hold_path.read_bytes(), contents)

    def test_timeout_without_a_grant_names_both_paths(self):
        self.assert_grant_timeout(*self.run_script("acquire"))


class OnnxSmokeCleanupTests(unittest.TestCase):
    def run_smoke(self, *, ready, cleanup_race):
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp)
            models = work / "models"
            (models / "models--Qdrant--all-MiniLM-L6-v2-onnx").mkdir(parents=True)
            ort = work / "libonnxruntime.dylib"
            ort.touch()
            binary = work / "aft"
            binary.touch()
            message = "aft subc: semantic_index ready" if ready else "fixture: broker emitted no ready marker"
            script = textwrap.dedent(r"""
                source "$1"
                python3() {
                  [ "${1##*/}" = shipped_aft_smoke.py ] && [ "$2" = onnx ] && [ -f "$3" ] &&
                    [ -d "$4/storage/semantic/models" ] && [ "$5" = --runtime ] && [ "$6" = "$CK_SMOKE_ORT_DYLIB" ] || return 1
                  printf '%s\n' "$SMOKE_RESULT"
                }
                rm_calls=0
                rm() {
                  rm_calls=$((rm_calls + 1))
                  echo "cleanup attempt $rm_calls" >&2
                  if [ "$CLEANUP_RACE" = 1 ] && [ "$rm_calls" = 1 ]; then
                    mkdir -p "$2/home/.npm"
                    touch "$2/home/.npm/version-debug.log"
                    return 1
                  fi
                  command rm "$@"
                }
                sleep() { :; }
                lsof() {
                  [ "$1 $2 $3" = '+c 0 +D' ] && [ -f "$4/home/.npm/version-debug.log" ] || return 1
                  echo 'COMMAND PID'
                  echo 'npm 12345'
                  return 1
                }
                ck_aft_smoke_onnx "$2" release-e2e
            """)
            result = subprocess.run(
                ["bash", "-e", "-o", "pipefail", "-c", script, "smoke-test",
                 str(ROOT / "scripts/lib/ck-aft-signature.sh"), str(binary)],
                env={**os.environ, "CK_SMOKE_ORT_DYLIB": str(ort), "CK_SMOKE_MODEL_CACHE": str(models),
                     "TMPDIR": temp, "SMOKE_RESULT": message, "CLEANUP_RACE": str(int(cleanup_race))},
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(list(work.glob("ck-aft-smoke.*")), [], result.stderr)
            return result

    def test_successful_onnx_smoke_cleans_up_once(self):
        result = self.run_smoke(ready=True, cleanup_race=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cleanup attempt 1", result.stderr)
        self.assertNotIn("cleanup attempt 2", result.stderr)
        self.assertIn("built a semantic index", result.stdout)

    def test_onnx_smoke_names_holder_and_fails_even_when_retry_succeeds(self):
        result = self.run_smoke(ready=True, cleanup_race=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("version-debug.log", result.stderr)
        self.assertIn("npm 12345", result.stderr)
        self.assertIn("cleanup attempt 2", result.stderr)
        self.assertIn("workspace removed on retry", result.stderr)
        self.assertNotIn("could not load", result.stderr)
        self.assertIn("aft subc: semantic_index ready", result.stderr)

    def test_onnx_smoke_checks_ready_marker_even_after_cleanup_failure(self):
        result = self.run_smoke(ready=False, cleanup_race=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cleanup attempt 2", result.stderr)
        self.assertIn("ONNX Runtime smoke failed: the signed binary could not load", result.stderr)
        self.assertIn("broker emitted no ready marker", result.stderr)


class NativeReleaseWorkflowTests(unittest.TestCase):
    def test_macos_build_signing_uses_shared_hardened_policy_after_strip(self):
        jobs = self.workflow("_release-macos.yml")["jobs"]
        for job_name, binary in (
            ("build-darwin-arm64", "target/release/aft"),
            ("build-darwin-x64", "target/x86_64-apple-darwin/release/aft"),
        ):
            with self.subTest(job=job_name):
                steps = release_steps(jobs[job_name])
                strip = next(i for i, step in enumerate(steps) if step.get("name") == "Strip binary")
                sign = next(i for i, step in enumerate(steps) if f"ck_aft_sign_build {binary}" in step.get("run", ""))
                self.assertLess(strip, sign)
                self.assertIn("source scripts/lib/ck-aft-signature.sh", steps[sign]["run"])
                self.assertIn(f"ck_aft_check_build_signature {binary} release", steps[sign]["run"])
                self.assertNotIn("codesign -f -s -", commands(jobs[job_name]))

    def test_macos_release_composites_hand_over_only_a_bundle_and_its_rust_version(self):
        for arch, target in (("arm64", ""), ("x64", "--target x86_64-apple-darwin ")):
            with self.subTest(arch=arch):
                job = self.workflow("_release-macos.yml")["jobs"][f"build-darwin-{arch}"]
                wrapper = next(step for step in job["steps"] if step.get("uses") == f"./.github/actions/release-darwin-{arch}")
                self.assertEqual(job["outputs"]["rust_version"], f"${{{{ steps.{wrapper['id']}.outputs.rust_version }}}}")
                action = parser.parse_workflow(str(ROOT / wrapper["uses"] / "action.yml"))
                bundle = next(step for step in action["runs"]["steps"] if "pack-binary" in step.get("run", ""))
                self.assertEqual(bundle["run"], f'python3 scripts/native-release-artifact.py pack-binary {target}'
                                                f'--archive "$RUNNER_TEMP/release.tar" --dsym release-dsym/aft-darwin-{arch}-dsym.zip')
                self.assertEqual(action["outputs"]["rust_version"]["value"], f"${{{{ steps.{bundle['id']}.outputs.rust_version }}}}")
                # A raw binary would let ad-hoc bytes reach publication around the signing job.
                uploads = [step["with"]["name"] for step in action["runs"]["steps"] if step.get("uses") == "actions/upload-artifact@v4"]
                self.assertEqual(uploads, [f"shipped-darwin-{arch}-${{{{ github.sha }}}}"])

    def test_macos_smokes_share_card_checks_on_unchanged_shipped_bytes(self):
        job = self.workflow("release.yml")["jobs"]["e2e-darwin-arm64"]
        steps = job["steps"]
        smoke = next(i for i, step in enumerate(steps) if step.get("name") == "Verify hardened ONNX and Pulley loads")
        before = "\n".join(step.get("run", "") for step in steps[:smoke])
        after = "\n".join(step.get("run", "") for step in steps[smoke + 1:])
        self.assertIn("unpack-binary", before)
        self.assertIn("ck_aft_check_release_signature target/release/aft", before)
        self.assertIn("verify-binary", after)
        self.assertNotIn("if", steps[smoke])
        self.assertNotIn("continue-on-error", steps[smoke])
        run = steps[smoke]["run"]
        for expected in (
            'shipped_aft_smoke.py onnx-install target/release/aft "$smoke/download"',
            'ck_aft_smoke_onnx "$PWD/target/release/aft"',
            'ck_aft_smoke_grammar "$PWD/target/release/aft"',
        ):
            self.assertIn(expected, run)
        stage_card = (ROOT / "scripts/stage-card.sh").read_text()
        self.assertIn('ck_aft_smoke_onnx "$TMP" stage-card', stage_card)
        self.assertIn('ck_aft_smoke_grammar "$TMP" stage-card', stage_card)

    def test_intel_smokes_the_signed_app_on_native_hardware_without_building(self):
        job = self.workflow("release.yml")["jobs"]["e2e-darwin-x64"]
        self.assertEqual(job["runs-on"], "macos-15-intel")
        self.assertEqual(job["if"], "needs.build-macos.outputs.darwin_x64_hold_granted == 'true'")
        self.assertLessEqual(int(job["timeout-minutes"]), 15)
        self.assertTrue(all(step["if"] == "env.AFT_MACOS_APP == 'true'" for step in job["steps"]))
        [run] = [step["run"] for step in job["steps"] if "run" in step]
        self.assertIn('"$RUNNER_TEMP/signed-darwin-x64/release.tar" release', run)
        self.assertNotRegex(json.dumps(job), r"setup-(?:bun|node)|rust-toolchain|cargo |ck_aft_smoke_onnx|continue-on-error")
        helper = (ROOT / "scripts/release-macos-app.sh").read_text()
        for check in ('ck_aft_check_release_signature', 'ck_aft_check_dsym',
                      'ck_aft_check_system_libraries "$program"', '"$program" --version', 'ck_aft_smoke_grammar "$program"'):
            self.assertIn(check, helper)

    def test_mac_and_windows_release_jobs_prepare_node_and_python_before_invoking_them(self):
        jobs = self.workflow("release.yml")["jobs"]
        self.assertFalse(any("self-hosted" in job.get("runs-on", []) for job in jobs.values()))
        macos = self.workflow("_release-macos.yml")["jobs"]
        windows = {name: jobs[name] for name in ("build-win32-arm64", "build-win32-x64", "e2e-win32-x64")}
        for name, job in (macos | windows).items():
            with self.subTest(job=name):
                steps = release_steps(job)
                for action, tool, version in (("actions/setup-node@v5", "node", "24"),
                                              ("actions/setup-python@v6", "python3", "3.14")):
                    pattern = r"\bpython(?:3)?\s" if tool == "python3" else r"\bnode\s"
                    uses = [i for i, step in enumerate(steps) if re.search(pattern, step.get("run", ""))]
                    if not uses:
                        self.assertTrue(tool == "python3" or name == "e2e-win32-x64")
                        continue
                    setup = next(i for i, step in enumerate(steps) if step.get("uses") == action)
                    self.assertLess(setup, uses[0])
                    key = "node-version" if tool == "node" else "python-version"
                    self.assertEqual(steps[setup]["with"][key], version)
                    if tool == "python3":
                        if name in windows:
                            self.assertNotIn("if", steps[setup])
                        else:
                            self.assertEqual(steps[setup]["if"], "runner.environment == 'github-hosted'")
                native = next(i for i, step in enumerate(steps) if step.get("uses") == "./.github/actions/native-ci-state")
                tool = "python" if name == "e2e-win32-x64" else "node"
                first_use = next(i for i, step in enumerate(steps) if re.search(rf"\b{tool}\s", step.get("run", "")))
                self.assertLess(native, first_use)
                if name.startswith("build-darwin-"):
                    self.assertEqual(steps[native]["with"]["phase"], "python")

    def test_windows_release_jobs_set_up_hosted_tools_and_preserve_the_artifact_contract(self):
        jobs = self.workflow("release.yml")["jobs"]
        for job_id, target, name, runner in (
            ("build-win32-arm64", "aarch64-pc-windows-msvc", "Build Windows ARM64", "windows-11-arm"),
            ("build-win32-x64", "x86_64-pc-windows-msvc", "Build Windows x64", "windows-2025"),
            ("e2e-win32-x64", "x86_64-pc-windows-msvc", "Shipped E2E (Windows x64)", "windows-2025"),
        ):
            with self.subTest(job=job_id):
                job = jobs[job_id]
                self.assertEqual(job["name"], name)
                self.assertEqual(job["runs-on"], runner)
                steps = job["steps"]
                self.assertEqual(steps[1]["uses"], "actions/setup-python@v6")
                self.assertEqual(steps[2]["uses"], "./.github/actions/native-ci-state")
                self.assertEqual(steps[2]["with"]["rust-target"], target)
                self.assertIn("./.github/actions/windows-ci-defender", [step.get("uses") for step in steps])
                rust = next(step for step in steps if str(step.get("uses")).startswith("dtolnay/rust-toolchain@"))
                self.assertEqual(rust["with"]["targets"], target)
                if job_id == "build-win32-arm64":
                    self.assertEqual(rust["with"]["toolchain"], "1.100.1-aarch64-pc-windows-msvc")
                if job_id == "e2e-win32-x64":
                    version = "${{ needs.build-win32-x64.outputs.rust_version }}"
                    self.assertEqual(steps[2]["with"]["rust-version"], version)
                    self.assertEqual(rust["with"]["toolchain"], version)
                for step in steps:
                    action = step.get("uses", "")
                    if action.startswith("dtolnay/rust-toolchain@"):
                        self.assertNotIn("if", step)
                    if action == "./.github/actions/setup-bun":
                        self.assertEqual(step["with"]["no-cache"], "true")
                    if step.get("run", "").startswith("cargo build"):
                        self.assertEqual(step["env"]["CARGO_TARGET_DIR"],
                                         "${{ env.AFT_CI_TARGET_DIR || format('{0}/target', github.workspace) }}")
                self.assertNotIn("RUSTC_WRAPPER", job.get("env", {}))
                self.assertNotIn("SCCACHE_GHA_ENABLED", job.get("env", {}))
                self.assertEqual(steps[-1], {"uses": "./.github/actions/native-ci-state", "if": "always()",
                                            "with": {"phase": "cleanup"}})
                if job_id.startswith("build-"):
                    # Fat LTO needs the larger commit limit; the shared action sets it up.
                    pagefile = next(i for i, step in enumerate(steps)
                                    if step.get("uses") == "./.github/actions/windows-ci-pagefile")
                    first_cargo = next(i for i, step in enumerate(steps)
                                       if re.search(r"\bcargo (?:build|rustc)\b", step.get("run", "")))
                    self.assertNotIn("if", steps[pagefile])
                    self.assertLess(pagefile, first_cargo)
                    build = next(i for i, step in enumerate(steps) if step.get("name") == "Build")
                    self.assertIn(f"--legacy-msvc-profile-dir {target}/release", steps[build]["run"])
                    self.assertIn(f"cargo rustc --release --bin aft --target {target}", steps[build]["run"])
                    self.assertIn("ci-stage-aft.py --pdb", steps[build]["run"])
                    self.assertEqual(steps[build]["env"]["CARGO_TARGET_DIR"], "${{ env.AFT_CI_JOB_DIR }}/cargo-target")
                    self.assertEqual(steps[build]["env"]["CARGO_BUILD_BUILD_DIR"],
                                     "${{ env.AFT_CI_TARGET_DIR || format('{0}/target', github.workspace) }}")
                    stage = next(i for i, step in enumerate(steps)
                                 if step.get("name") == "Stage the built binary for the existing artifact contract")
                    self.assertIn('$source = "$env:AFT_CI_JOB_DIR/aft.exe"', steps[stage]["run"])
                    self.assertIn("Get-FileHash $source", steps[stage]["run"])
                    upload = next(i for i, step in enumerate(steps) if step.get("uses") == "actions/upload-artifact@v4")
                    self.assertLess(build, stage)
                    self.assertLess(stage, upload)
        arm = commands(jobs["build-win32-arm64"])
        self.assertIn("Hostarm64/arm64/cl.exe", arm)
        self.assertIn("Hostx64/arm64/cl.exe", arm)
        self.assertIn("lib/arm64/vcruntime.lib", arm)
        e2e = jobs["e2e-win32-x64"]
        run = next(step for step in e2e["steps"] if step.get("name") == "Run shipped E2E suite")
        self.assertIn('shipped_aft_smoke.py shipped "$env:AFT_BINARY_PATH"', run["run"])

    def test_windows_release_enables_static_crt_for_both_msvc_targets(self):
        with (ROOT / ".cargo/config.toml").open("rb") as handle:
            config = tomllib.load(handle)
        for target in ("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc"):
            with self.subTest(target=target):
                flags = config["target"][target]["rustflags"]
                self.assertIn(("-C", "target-feature=+crt-static"), zip(flags, flags[1:]))

    def test_windows_release_jobs_do_not_override_cargo_rustflags(self):
        workflow = self.workflow("release.yml")
        flags = re.compile(r"\b(?:RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS)\b", re.IGNORECASE)
        # Follow literal script paths and local actions without running the workflow.
        script_refs = re.compile(
            r"(?<![\w/.-])(?:\./)?((?:scripts|tests|packages|\.github/actions)/"
            r"[\w/.-]+\.(?:sh|ps1|cmd|bat|py|[cm]?js|ts))\b"
        )
        visited = set()

        def check_source(source, text):
            if source == "scripts/native-release-artifact.py":
                # The artifact manifest records these variables but does not set them.
                text = re.sub(r'^ENV_KEYS = \((?:"[A-Z_]+"(?:, )?)+\)$', "", text, flags=re.MULTILINE)
            self.assertNotRegex(text, flags, f"{source} must not override the MSVC Cargo config")
            for name in script_refs.findall(text.replace("\\", "/")):
                path = ROOT / name
                if path.is_file() and path not in visited:
                    visited.add(path)
                    check_source(name, path.read_text(encoding="utf-8"))

        def check_scope(source, scope):
            for key in ("env", "run", "with"):
                check_source(f"{source} {key}", str(scope.get(key, "")))
            action = scope.get("uses", "")
            if action.startswith("./"):
                path = ROOT / action
                if path.is_dir():
                    path = path / ("action.yml" if (path / "action.yml").exists() else "action.yaml")
                if path not in visited:
                    visited.add(path)
                    check_scope(str(path.relative_to(ROOT)), parser.parse_workflow(str(path)))
            for job_id, job in scope.get("jobs", {}).items():
                check_scope(f"{source} job {job_id}", job)
            for step in scope.get("steps", []):
                check_scope(f"{source} step {step.get('name', step.get('uses', 'run'))}", step)
            if "runs" in scope:
                check_scope(f"{source} runs", scope["runs"])

        check_source("release.yml env", str(workflow.get("env", {})))
        for job_id in ("build-win32-arm64", "build-win32-x64", "e2e-win32-x64"):
            with self.subTest(job=job_id):
                check_scope(f"release.yml job {job_id}", workflow["jobs"][job_id])

    def test_windows_release_checks_both_executables_before_shipping(self):
        workflow = self.workflow("release.yml")
        for arch, target in (("arm64", "aarch64-pc-windows-msvc"), ("x64", "x86_64-pc-windows-msvc")):
            with self.subTest(arch=arch):
                job = workflow["jobs"][f"build-win32-{arch}"]
                steps = job["steps"]
                toolchain = next(step for step in steps if str(step.get("uses")).startswith("dtolnay/rust-toolchain@"))
                self.assertIn("llvm-tools", toolchain["with"]["components"])
                stage = next(i for i, step in enumerate(steps) if step.get("name") == "Stage the built binary for the existing artifact contract")
                launcher = next(i for i, step in enumerate(steps) if "-p aft-mxc-launch" in step.get("run", ""))
                check = next(i for i, step in enumerate(steps) if "scripts/check-windows-crt.py" in step.get("run", ""))
                artifact = next(i for i, step in enumerate(steps) if (
                    step.get("id") == "bundle" or step.get("with", {}).get("name") == f"win32-{arch}"
                ))
                self.assertLess(max(stage, launcher), check)
                # CortexKit installs only AFT's program, so it must carry the launcher.
                builds = [i for i, step in enumerate(steps) if "-p agent-file-tools" in step.get("run", "")]
                self.assertTrue(builds)
                for build in builds:
                    self.assertLess(launcher, build)
                    self.assertRegex(steps[build]["run"], r"--features \S*\bbuilt-in-windows-launcher\b")
                    self.assertEqual(steps[build]["env"]["AFT_WINDOWS_LAUNCHER"],
                                     f"${{{{ github.workspace }}}}/target/{target}/release/aft-mxc-launch.exe")
                self.assertLess(check, artifact)
                self.assertNotIn("if", steps[check])
                self.assertNotIn("continue-on-error", steps[check])
                self.assertEqual(steps[check]["run"],
                                 f"python scripts/check-windows-crt.py target/{target}/release/aft.exe "
                                 f"target/{target}/release/aft-mxc-launch.exe")

    def test_windows_arm64_release_validates_clang_and_actual_coff_target_before_building(self):
        steps = self.workflow("release.yml")["jobs"]["build-win32-arm64"]["steps"]
        probe = next(i for i, step in enumerate(steps)
                     if step.get("name") == "Verify LLVM ARM64 support")
        build = next(i for i, step in enumerate(steps) if step.get("name") == "Build")
        self.assertLess(probe, build)
        self.assertNotIn("if", steps[probe])
        self.assertNotIn("continue-on-error", steps[probe])
        self.assertEqual(steps[probe]["shell"], "pwsh")
        run = steps[probe]["run"]
        self.assertIn("Get-Command clang -CommandType Application", run)
        self.assertIn('throw "clang is missing from the runner PATH', run)
        self.assertIn("& $clang.Source --version", run)
        self.assertIn("--target=aarch64-pc-windows-msvc -c $source -o $object", run)
        self.assertIn("$LASTEXITCODE -ne 0", run)
        self.assertIn("$env:AFT_CI_JOB_DIR", run)
        self.assertIn("$bytes[0] -ne 0x64 -or $bytes[1] -ne 0xaa", run)
        self.assertIn("finally {", run)
        self.assertIn("Remove-Item -LiteralPath $source, $object", run)
        self.assertNotRegex(run, r"(?i)\b(winget|choco|scoop|Install-Package|Invoke-WebRequest)\b")

    def workflow(self, name):
        return parser.parse_workflow(str(ROOT / ".github/workflows" / name))

    def test_main_and_train_native_e2e_use_the_staging_selector(self):
        self.assertEqual(self.workflow("tests.yml")["jobs"]["e2e"]["with"]["cargo_profile"], "stage")
        suite = self.workflow("_e2e-suite.yml")
        self.assertEqual(suite["on"]["workflow_call"]["inputs"]["cargo_profile"]["default"], "stage")
        self.assertFalse(any(job.startswith("release-library-") for job in suite["jobs"]))
        for suffix, name in (("macos", "E2E (macOS native)"), ("windows", "E2E (Windows native)")):
            job = suite["jobs"][f"e2e-{suffix}"]
            self.assertEqual(job["name"], name)
            self.assertNotIn("needs", job)
            self.assertEqual(parser.landing_condition(job["if"]), "${{ github.event_name != 'pull_request' }}")
            self.assertNotIn("pack-binary", commands(job))

    def test_macos_landing_e2e_uses_debug_without_changing_publication(self):
        job = self.workflow("_e2e-suite.yml")["jobs"]["e2e-macos"]
        self.assertEqual(job["env"]["CARGO_PROFILE"], "${{ inputs.cargo_profile == 'stage' && 'dev' || 'release' }}")
        self.assertEqual(job["env"]["CARGO_PROFILE_DEV_DEBUG"], "line-tables-only")
        self.assertIn('cargo rustc --profile "$CARGO_PROFILE"', commands(job))
        for command in ('codesign -f -s - "$AFT_CI_JOB_DIR/aft"',
                        'codesign --verify --strict "$AFT_CI_JOB_DIR/aft"',
                        '"$AFT_CI_JOB_DIR/aft" --version'):
            self.assertIn(command, commands(job))
        run = next(step for step in job["steps"] if "bash tests/macos-e2e/run.sh" in step.get("run", "").splitlines())
        self.assertEqual(run["env"]["AFT_BINARY_PATH"], "${{ env.AFT_CI_JOB_DIR }}/aft")

    def test_macos_e2e_reuses_coreutils_without_write_access_to_homebrew(self):
        source = (ROOT / "tests/macos-e2e/run.sh").read_text()
        start = source.index('echo "── Installing GNU coreutils')
        end = source.index("# ---- Install OpenCode", start)
        for executable in ("timeout", "gtimeout"):
            with self.subTest(executable=executable), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                tools = root / "bin"
                tools.mkdir()
                for name in ("bash", "mkdir", "ln"):
                    installed = shutil.which(name)
                    assert installed is not None
                    (tools / name).symlink_to(installed)
                executables = {
                    tools / executable: '#!/bin/sh\nprintf "fixture timeout\\n"\n',
                    tools / "brew": '#!/bin/sh\necho "brew must not run, even for prefix queries" >&2\nexit 99\n',
                }
                for path, content in executables.items():
                    path.write_text(content)
                    path.chmod(0o755)
                result = subprocess.run(
                    [str(tools / "bash"), "-e", "-c", source[start:end] + "\ntimeout --version\n"],
                    capture_output=True, text=True,
                    env={**os.environ, "PATH": str(tools), "RUNNER_TEMP": str(root / "runner-temp")},
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("fixture timeout", result.stdout)
                expected = tools / "timeout" if executable == "timeout" else root / "runner-temp/aft-e2e-tools/timeout"
                self.assertIn(str(expected), result.stdout)

    def test_every_publish_job_requires_a_run_that_passed_shipped_e2e(self):
        jobs = self.workflow("release.yml")["jobs"]
        macos = self.workflow("_release-macos.yml")["jobs"]
        for name in PUBLISH_JOBS:
            with self.subTest(job=name):
                # The tested run ended with success, so its E2E jobs did, too:
                # none of them may fail without failing the run.
                self.assertIn("tested-run", jobs[name]["needs"])
                self.assertIn("gate", jobs[name]["needs"])
                self.assertEqual(jobs[name]["if"], publish_job_condition(name))
        run_tests = set(jobs["installer-assets"]["needs"])
        self.assertTrue({f"e2e-{platform}" for platform in COVERED} <= run_tests)
        # The files that publishing needs include the installer assets, which only
        # a run with every one of these jobs has.
        self.assertIn('"installer-assets"', (ROOT / "scripts/release-tested-run.py").read_text())
        for platform, (target, harness, binary) in COVERED.items():
            with self.subTest(platform=platform):
                is_macos = platform == "darwin-arm64"
                build = (macos if is_macos else jobs)[f"build-{platform}"]
                self.assertGreater(int(build["timeout-minutes"]), 0)
                self.assertIn("build --release", commands(build))
                self.assertNotIn("select-native-release-artifact", commands(build))
                self.assertIn("pack-binary", commands(build))
                e2e = jobs[f"e2e-{platform}"]
                if is_macos:
                    self.assertEqual(e2e["needs"], ["build-macos", "sign-macos"])
                    self.assertEqual(e2e["if"], "needs.build-macos.outputs.darwin_arm64_hold_granted == 'true'")
                    rust = next(step for step in e2e["steps"] if str(step.get("uses")).startswith("dtolnay/rust-toolchain@"))
                    self.assertEqual(rust["with"]["toolchain"], "${{ needs.build-macos.outputs.rust_version }}")
                else:
                    self.assertEqual(e2e["needs"], f"build-{platform}")
                    self.assertNotIn("if", e2e)
                self.assertNotIn("continue-on-error", e2e)
                self.assertNotIn("cargo build", commands(e2e))
                self.assertNotRegex(json.dumps(e2e), r"setup-bun|packages/|tests/(?:docker|macos-e2e|windows-e2e)|aft-pipe")
                self.assertIn(harness, commands(e2e))
                download = next(step for step in e2e["steps"] if step.get("uses") == "actions/download-artifact@v4")
                stage = "signed" if is_macos else "shipped"
                self.assertEqual(download["with"]["name"], f"{stage}-{platform}-${{{{ github.sha }}}}")
                self.assertNotIn("run-id", download["with"])
                self.assertIn("unpack-binary", commands(e2e))
                if platform != "darwin-arm64":
                    self.assertIn(target, commands(e2e))
                self.assertEqual(e2e["steps"][0]["uses"], "actions/checkout@v5")
                self.assertNotIn("with", e2e["steps"][0])
                test_step = next(step for step in e2e["steps"] if step.get("name") == "Run shipped E2E suite")
                self.assertIn(binary, test_step["env"]["AFT_BINARY_PATH"].replace("\\", "/"))
                self.assertNotIn("if", test_step)
                self.assertNotIn("continue-on-error", test_step)
        profile = (ROOT / "Cargo.toml").read_text()
        self.assertIn("lto = true", profile)
        self.assertIn("codegen-units = 1", profile)

    def test_published_artifacts_are_verified_tested_bytes_not_rebuilds(self):
        jobs = self.workflow("release.yml")["jobs"]
        for platform in COVERED:
            with self.subTest(platform=platform):
                e2e = jobs[f"e2e-{platform}"]
                steps = e2e["steps"]
                run_index = next(i for i, step in enumerate(steps) if step.get("name") == "Run shipped E2E suite")
                verify_index = next(i for i, step in enumerate(steps) if step.get("name") == "Verify tested bytes are unchanged")
                self.assertIn(" verify-binary ", steps[verify_index]["run"])
                upload_index = next(i for i, step in enumerate(steps) if step.get("uses") == "actions/upload-artifact@v4" and step["with"]["name"].startswith("tested-"))
                self.assertLess(run_index, verify_index)
                self.assertLess(verify_index, upload_index)
                self.assertNotIn("if", steps[verify_index])
                self.assertNotIn("if", steps[upload_index])
                self.assertNotIn("continue-on-error", steps[verify_index])
                self.assertEqual(steps[upload_index]["with"]["name"], f"tested-{platform}-${{{{ github.sha }}}}")
                stage = "signed" if platform == "darwin-arm64" else "shipped"
                self.assertEqual(steps[upload_index]["with"]["path"], f"${{{{ runner.temp }}}}/{stage}-{platform}/release.tar")
                download = next(step for step in steps if step.get("uses") == "actions/download-artifact@v4")
                self.assertEqual(download["with"]["path"] + "/release.tar", steps[upload_index]["with"]["path"])
                for publish in ("publish-npm", "github-release", "installer-assets"):
                    job = jobs[publish]
                    commit = "${{ github.sha }}" if publish == "installer-assets" else TESTED_COMMIT
                    tested_download = next(step for step in job["steps"] if step.get("uses") == "actions/download-artifact@v4" and step.get("with", {}).get("name") == f"tested-{platform}-{commit}")
                    if publish == "installer-assets":
                        self.assertNotIn("run-id", tested_download["with"])
                    verification = next(step for step in job["steps"] if "unpack-published" in step.get("run", "") and f"tested-{platform}/release.tar" in step["run"])
                    self.assertNotIn("if", verification)
                    self.assertNotIn("continue-on-error", verification)
                    expected_destination = f"packages/npm/{platform}/bin/aft" if publish == "publish-npm" else f"release-assets/aft-{platform}"
                    if publish != "publish-npm" and platform == "win32-x64":
                        expected_destination = "artifacts/win32-x64/aft.exe"
                    self.assertIn(expected_destination, verification["run"])
                    self.assertNotIn("cargo build", commands(job))

    @unittest.skipUnless(shutil.which("npm") and os.name != "nt", "requires release host npm")
    def test_npm_gate_requires_binaries_notices_and_license_in_each_platform_pack(self):
        jobs = self.workflow("release.yml")["jobs"]
        validate = "node scripts/validate-packages.mjs --check-platform-packs"
        for job in ("rehearse-publish", "publish-npm"):
            self.assertIn(validate, commands(jobs[job]))

        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="platform-npm-pack-", dir=scratch) as temp:
            root = Path(temp)
            manifests = [ROOT / "packages/npm" / platform / "package.json" for platform in PLATFORMS]
            manifests.extend(ROOT / "packages" / package / "package.json" for package in (
                "aft-bridge", "aft-cli", "opencode-plugin", "pi-plugin",
            ))
            for source in [ROOT / "LICENSE", *(ROOT / "scripts" / name for name in ("validate-packages.mjs", "stage-npm-notices.py")), *manifests]:
                destination = root / source.relative_to(ROOT)
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, destination)
            (root / "assets").mkdir()
            for platform in PLATFORMS:
                bin_dir = root / "packages/npm" / platform / "bin"
                bin_dir.mkdir()
                windows = platform.startswith("win32-")
                (bin_dir / ("aft.exe" if windows else "aft")).write_bytes(b"fixture binary")
                if windows:
                    (bin_dir / "aft-mxc-launch.exe").write_bytes(b"fixture launcher")
                with ZipFile(root / "assets" / f"ck-aft-{platform.replace('win32', 'windows')}.zip", "w") as archive:
                    archive.writestr("THIRD-PARTY-NOTICES.md", f"notices for {platform}")

            result = subprocess.run(validate.split(), cwd=root, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result)
            for platform in PLATFORMS:
                for name in ("LICENSE", "THIRD-PARTY-NOTICES.md"):
                    self.assertIn(f"[@cortexkit/aft-{platform}] npm pack is missing nonempty {name}", result.stderr)

            subprocess.run([sys.executable, "scripts/stage-npm-notices.py", "assets"], cwd=root, check=True, capture_output=True)
            for platform in PLATFORMS:
                package = root / "packages/npm" / platform
                self.assertEqual((package / "THIRD-PARTY-NOTICES.md").read_text(), f"notices for {platform}")
                self.assertEqual((package / "LICENSE").read_bytes(), (ROOT / "LICENSE").read_bytes())
            result = subprocess.run(validate.split(), cwd=root, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            # npm 11 prints a list, npm 12 an object keyed by package name. The
            # stand-in turns this host's form into the other one.
            stand_in = root / "stand-in/npm"
            stand_in.parent.mkdir()
            stand_in.write_text(f"#!{sys.executable}\n" + """import json, subprocess, sys
packs = json.loads(subprocess.check_output([""" + repr(shutil.which("npm")) + """, *sys.argv[1:]]))
print(json.dumps({pack["name"]: pack for pack in packs} if isinstance(packs, list) else list(packs.values())))
""")
            stand_in.chmod(0o755)
            other_form = {**os.environ, "PATH": f"{stand_in.parent}{os.pathsep}{os.environ['PATH']}"}
            result = subprocess.run(validate.split(), cwd=root, env=other_form, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            (root / "packages/npm/win32-arm64/bin/aft-mxc-launch.exe").unlink()
            result = subprocess.run(validate.split(), cwd=root, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result)
            self.assertIn("[@cortexkit/aft-win32-arm64] npm pack is missing nonempty bin/aft-mxc-launch.exe", result.stderr)

            with ZipFile(root / "assets/ck-aft-linux-x64.zip", "w") as archive:
                archive.writestr("ck-aft", "a ZIP without notices")
            result = subprocess.run([sys.executable, "scripts/stage-npm-notices.py", "assets"], cwd=root, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result)
            self.assertIn("ck-aft-linux-x64.zip has no THIRD-PARTY-NOTICES.md", result.stderr)

    def test_npm_jobs_add_the_installer_notices_before_validating_the_packages(self):
        jobs = self.workflow("release.yml")["jobs"]
        for job in ("rehearse-publish", "publish-npm"):
            with self.subTest(job=job):
                steps = jobs[job]["steps"]
                names = [step.get("name") for step in steps]
                download = steps[names.index("Download installer assets for their notices")]
                source = {} if job == "rehearse-publish" else FROM_TESTED_RUN
                self.assertEqual(download["with"], {**source, "name": "installer-assets", "path": "${{ runner.temp }}/installer-assets"})
                stage = names.index("Add notices and license to the platform packages")
                self.assertEqual(steps[stage]["run"], 'python3 scripts/stage-npm-notices.py "$RUNNER_TEMP/installer-assets"')
                validate = next(i for i, step in enumerate(steps) if "--check-platform-packs" in step.get("run", ""))
                self.assertLess(names.index("Download installer assets for their notices"), stage)
                self.assertLess(stage, validate)
                for step in (steps[stage], steps[validate]):
                    self.assertNotIn("if", step)
                    self.assertNotIn("continue-on-error", step)

    def test_every_path_dependency_of_a_published_crate_is_published_first(self):
        # crates.io refuses a crate whose dependencies it can't resolve, and it
        # does so only at release time, after every build has passed: 0.63.2
        # failed this way when a path dependency was marked `publish = false`.
        publish = self.workflow("release.yml")["jobs"]["publish-crates"]
        self.assertIn('bash scripts/publish-crates.sh "$GITHUB_REF_NAME"', commands(publish))
        run = (ROOT / "scripts/publish-crates.sh").read_text()

        def path_dependencies(manifest_dir):
            manifest = tomllib.loads((manifest_dir / "Cargo.toml").read_text())
            tables = [manifest.get("dependencies", {}), manifest.get("build-dependencies", {})]
            tables += [t.get("dependencies", {}) for t in manifest.get("target", {}).values()]
            tables += [t.get("build-dependencies", {}) for t in manifest.get("target", {}).values()]
            for table in tables:
                for key, spec in table.items():
                    if isinstance(spec, dict) and "path" in spec:
                        yield key, spec, (manifest_dir / spec["path"]).resolve()

        # Check every edge, not only each dependency's position before AFT:
        # siblings can all precede AFT while still preceding their own dependencies.
        dry_run = next(
            step["run"] for step in self.workflow("release.yml")["jobs"]["rehearse-publish"]["steps"]
            if step.get("name") == "Rehearse crates.io publishing"
        )
        package_order = re.search(
            r"release_crates=\(([^)]+)\)", (ROOT / "scripts/release.sh").read_text()
        ).group(1).split()
        dry_order = re.findall(r"-p ([\w-]+)", dry_run)
        publishing = next(step["run"] for step in publish["steps"] if step.get("name") == "Rehearse crates.io publishing")
        self.assertEqual(re.findall(r"-p ([\w-]+)", publishing), dry_order)
        pending, seen = [ROOT / "crates/aft"], set()
        while pending:
            manifest_dir = pending.pop()
            parent = tomllib.loads((manifest_dir / "Cargo.toml").read_text())["package"]["name"]
            for key, spec, dep_dir in path_dependencies(manifest_dir):
                if dep_dir not in seen:
                    seen.add(dep_dir)
                    pending.append(dep_dir)
                package = tomllib.loads((dep_dir / "Cargo.toml").read_text())["package"]
                name = package["name"]
                with self.subTest(dependency=key, package=name):
                    self.assertNotEqual(package.get("publish"), False, f"{name} must be publishable")
                    self.assertIn("version", spec, f"{key} needs a version pin to publish")
                    def publish_at(crate):
                        found = re.search(rf"\bpublish_crate {re.escape(crate)}(?![\w-])", run)
                        self.assertIsNotNone(found, f"publish-crates.sh must publish {crate}")
                        return found.start()
                    self.assertLess(publish_at(name), publish_at(parent), f"{name} must publish before {parent}")
                    for label, order in (("release.sh", package_order), ("publish dry-run", dry_order)):
                        self.assertIn(name, order, f"{label} must include {name}")
                        self.assertIn(parent, order, f"{label} must include {parent}")
                        self.assertLess(order.index(name), order.index(parent), f"{label}: {name} must precede {parent}")
        self.assertTrue(seen, "agent-file-tools has no path dependencies; the check found nothing")

    def test_version_sync_updates_layer_versions_and_all_path_pins(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        version = "0.65.1-rehearsal.1.1"
        with tempfile.TemporaryDirectory(dir=scratch) as temporary:
            fixture = Path(temporary)
            (fixture / "scripts").mkdir()
            shutil.copy2(ROOT / "scripts/version-sync.mjs", fixture / "scripts/version-sync.mjs")
            packages = ["aft-bridge", "opencode-plugin", "pi-plugin", "aft-cli"]
            packages += [f"npm/{platform}" for platform in ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "win32-arm64", "win32-x64")]
            for package in packages:
                manifest = fixture / "packages" / package / "package.json"
                manifest.parent.mkdir(parents=True)
                manifest.write_text(json.dumps({"version": "0.65.0"}))
            shutil.copy2(ROOT / "bun.lock", fixture / "bun.lock")
            workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
            manifests = [fixture / "Cargo.toml", *(fixture / member / "Cargo.toml" for member in workspace["members"])]
            for manifest in manifests:
                manifest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / manifest.relative_to(fixture), manifest)

            tools = fixture / "crates/aft-tools/Cargo.toml"
            with tools.open("a") as out:
                out.write(textwrap.dedent('''

                    [target.'cfg(any())'.dev-dependencies]
                    github-alias = { version = "0.74.0", package = "aft-github", path = "../aft-github" }
                    external = { path = "../../external", version = "0.65.0" }

                    [build-dependencies]
                    inspect-alias = { path = "../aft-inspect", package = "aft-inspect", version = "=0.74.0" }
                    aft-github = { version = "0.74.0" }
                    '''))
            sync = ["node", str(fixture / "scripts/version-sync.mjs"), version]
            before = [path.read_bytes() for path in manifests]
            engine = tomllib.loads((fixture / "crates/aft-engine/Cargo.toml").read_text())
            current = engine["package"]["version"]
            dry_run = subprocess.run([*sync, "--dry-run"], check=True, capture_output=True, text=True).stdout
            for change in (
                f"{Path('crates/aft-tools/Cargo.toml')}:\n  version: {current} → {version}",
                f"  aft-engine dep version: ={current} → ={version}",
                f"  github-alias dep version: 0.74.0 → {version}",
            ):
                self.assertIn(change, dry_run)
            self.assertNotIn("WARNING:", dry_run)
            self.assertEqual([path.read_bytes() for path in manifests], before)
            subprocess.run(sync, check=True, capture_output=True, text=True)
            changed = {path.relative_to(fixture).as_posix() for path, original in zip(manifests, before)
                       if path.read_bytes() != original}
            rejected = {path for path in changed if Path(path).name not in VERSION_FILE_NAMES}
            self.assertEqual(rejected, set(), "retry guard rejects version-sync changes")
            previous = {path: tomllib.loads(original.decode()) for path, original in zip(manifests, before)}
            releasable = {path.parent.resolve() for path, manifest in previous.items()
                          if "package" in manifest and manifest["package"].get("publish") is not False}
            for path, expected in previous.items():
                if path.parent.resolve() in releasable:
                    expected["package"]["version"] = version
                for section in (expected, expected.get("workspace", {}), *expected.get("target", {}).values()):
                    for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
                        for name, spec in section.get(kind, {}).items():
                            if isinstance(spec, dict) and "path" in spec and "version" in spec:
                                if (path.parent / spec["path"]).resolve() in releasable:
                                    exact = name in {"aft-engine", "aft-tools", "aft-subc", "inspect-alias"}
                                    spec["version"] = f"={version}" if exact else version
                with self.subTest(manifest=path.relative_to(fixture)):
                    self.assertEqual(tomllib.loads(path.read_text()), expected)


class ReleaseRehearsalWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.workflow = parser.parse_workflow(str(ROOT / ".github/workflows/release.yml"))
        self.jobs = self.workflow["jobs"]
        self.macos = parser.parse_workflow(str(ROOT / ".github/workflows/_release-macos.yml"))
        self.runner_jobs = {name: job for name, job in self.jobs.items() if name != "build-macos"} | self.macos["jobs"]
        self.rehearsal = self.jobs["rehearse-publish"]

    def test_nightly_reuses_dispatch_builds_without_the_tag_ci_gate(self):
        self.assertEqual(self.workflow["on"]["schedule"], [{"cron": "17 2 * * *"}])
        self.assertIn("workflow_dispatch", self.workflow["on"])
        self.assertEqual(self.workflow["on"]["push"], {"tags": ["v*"]})
        self.assertEqual(self.jobs["gate"]["if"], "github.event_name == 'push'")
        self.assertEqual(
            self.rehearsal["if"],
            "(github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') && "
            "needs.build-macos.outputs.darwin_arm64_hold_granted == 'true' && "
            "needs.build-macos.outputs.darwin_x64_hold_granted == 'true'",
        )
        required = {name for name in self.jobs if name.startswith(("build-", "e2e-", "sign-"))}
        # The rehearsal packs the notices that the installer ZIPs carry.
        self.assertEqual(set(self.rehearsal["needs"]), required | {"installer-assets", "step-from-release"})
        self.assertNotIn("gate", self.rehearsal["needs"])
        windows_jobs = {"build-win32-arm64", "build-win32-x64", "e2e-win32-x64"}
        self.assertTrue(windows_jobs <= required)
        self.assertIn("build-macos", required)
        for name in required:
            with self.subTest(job=name):
                job = self.jobs[name]
                if name in ("build-linux-arm64", "build-linux-x64", "build-win32-arm64", "build-win32-x64"):
                    self.assertEqual(job["if"], BUILD_GUARD)
                elif name not in ("e2e-darwin-arm64", "e2e-darwin-x64", "build-macos"):
                    self.assertNotIn("if", job)
                if name != "build-macos":
                    self.assertNotIn("mac-mini-window", job.get("needs", ()))
                self.assertNotIn("continue-on-error", job)
        self.assertEqual(self.rehearsal["permissions"], {"contents": "read", "actions": "read"})
        self.assertNotIn("secrets.", json.dumps(self.rehearsal))

    def test_reusable_macos_builds_keep_the_release_environment_and_permissions(self):
        # The switch for the macOS app concerns only jobs that package a built program.
        env = {name: value for name, value in self.workflow["env"].items() if name != "AFT_MACOS_APP"}
        self.assertEqual(self.macos["env"], env)
        self.assertNotIn("AFT_MACOS_APP", (ROOT / ".github/workflows/_release-macos.yml").read_text())
        self.assertEqual(self.macos["env"]["AFT_BUILD_GIT_SHA"], "${{ github.sha }}")
        self.assertEqual(self.macos["permissions"], self.workflow["permissions"])
        self.assertEqual(self.jobs["build-macos"]["permissions"], self.workflow["permissions"] | {"actions": "read"})
        self.assertEqual(self.macos["jobs"]["build-darwin-arm64"]["permissions"], {"contents": "read", "actions": "read"})
        self.assertNotIn("permissions", self.macos["jobs"]["build-darwin-x64"])

    def test_build_provenance_is_recorded_before_version_sync(self):
        steps_by_build = {
            name: self.jobs[name]["steps"]
            for name in ("build-linux-arm64", "build-linux-x64", "build-win32-arm64", "build-win32-x64")
        }
        for arch in ("arm64", "x64"):
            action = parser.parse_workflow(str(ROOT / f".github/actions/release-darwin-{arch}/action.yml"))
            steps_by_build[f"build-darwin-{arch}"] = action["runs"]["steps"]
        for name, steps in steps_by_build.items():
            with self.subTest(build=name):
                names = [step.get("name") for step in steps]
                self.assertEqual(names.count("Record build provenance"), 1)
                self.assertLess(names.index("Record build provenance"), names.index("Sync versions from tag"))

    def test_reusable_macos_builds_forward_both_toolchains_and_holds(self):
        outputs = self.macos["on"]["workflow_call"]["outputs"]
        self.assertEqual({name: output["value"] for name, output in outputs.items()}, {
            "rust_version": "${{ jobs.build-darwin-arm64.outputs.rust_version }}",
            "darwin_x64_rust_version": "${{ jobs.build-darwin-x64.outputs.rust_version }}",
            "darwin_arm64_hold_granted": "${{ jobs.build-darwin-arm64.outputs.hold_granted }}",
            "darwin_x64_hold_granted": "${{ jobs.build-darwin-x64.outputs.hold_granted }}",
        })

    def test_scheduled_mac_hold_skips_after_0600_or_if_the_grant_has_not_arrived(self):
        spec = importlib.util.spec_from_file_location("ci_mac_hold", ROOT / "scripts/ci/macos-hold.py")
        hold = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(hold)
        cutoff = datetime(2026, 9, 1, 6, tzinfo=timezone.utc)
        cases = (
            ("schedule", cutoff, False, False),
            ("schedule", cutoff - timedelta(seconds=1), False, True),
            ("schedule", cutoff - timedelta(seconds=1), True, True),
            ("push", cutoff, True, True),
            ("workflow_dispatch", cutoff, True, True),
        )
        for event, start, expect_grant, expect_request in cases:
            with self.subTest(event=event, start=start), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                now = start
                wait_durations = []
                env = dict(GITHUB_EVENT_NAME=event, GITHUB_RUN_ID="1", GITHUB_RUN_ATTEMPT="1",
                           GITHUB_JOB="build-darwin-arm64", GITHUB_OUTPUT=str(root / "output"),
                           GITHUB_STEP_SUMMARY=str(root / "summary"))

                def sleep(seconds):
                    nonlocal now
                    self.assertTrue((root / "hold.json").exists())
                    wait_durations.append(seconds)
                    now += timedelta(seconds=seconds)

                with (
                    mock.patch.dict(os.environ, env),
                    mock.patch.object(sys, "argv", ["macos-hold.py", "acquire", "--release-window"]),
                    mock.patch.object(hold.protocol, "HOLD_DIR", root),
                    mock.patch.object(hold.protocol, "GRANT_DIR", root),
                    mock.patch.object(hold.protocol, "utcnow", lambda: now),
                    mock.patch.object(hold.protocol.time, "sleep", sleep),
                    mock.patch.object(hold.protocol.Hold, "granted", return_value=expect_grant),
                    mock.patch.object(hold.protocol.Hold, "request", autospec=True,
                                      side_effect=hold.protocol.Hold.request) as request,
                ):
                    self.assertEqual(hold.main(), 0)
                    self.assertEqual(request.call_count, int(expect_request))

                self.assertEqual((root / "output").read_text(), f"granted={str(expect_grant).lower()}\n")
                self.assertEqual((root / "hold.json").exists(), expect_grant)
                self.assertEqual(wait_durations, [1.0] if expect_request and not expect_grant else [])
                self.assertEqual((root / "summary").exists(), not expect_grant)

    def test_schedule_and_dispatch_skip_every_external_publication_step(self):
        external_jobs, external_steps = set(), []
        for name, job in self.runner_jobs.items():
            for step in release_steps(job):
                run = step.get("run", "")
                # --dry-run must follow directly, so no other command on the line can supply it.
                publishes = re.search(r"\b(?:cargo|npm) publish\b(?! --dry-run )", run) or "publish-crates.sh" in run
                mutates_release = re.search(r"\b(?:gh release (?:create|upload|edit)|git (?:push|tag))\b", run)
                external_action = "github-releases-to-discord@" in step.get("uses", "")
                if publishes or mutates_release or external_action:
                    external_jobs.add(name)
                    external_steps.append(step.get("name"))
                    with self.subTest(job=name, step=step.get("name")):
                        # The step's own condition: a mistake in the job's can't publish.
                        self.assertEqual(step.get("if"), TAG_PUBLISH_GUARD)
                        expected = f"success() && {TAG_PUBLISH_GUARD}" if name == "discord-announce" else publish_job_condition(name)
                        self.assertEqual(job.get("if"), expected)
                elif name in (*PUBLISH_JOBS, "discord-announce"):
                    # Nothing else in these jobs holds a key that could publish.
                    self.assertNotIn("secrets.", json.dumps(step))
        self.assertEqual(external_jobs, {*PUBLISH_JOBS, "discord-announce"})
        self.assertEqual(external_steps, [
            "Publish to crates.io", "Publish platform packages", "Publish @cortexkit/aft-bridge",
            "Publish @cortexkit/aft-opencode", "Publish @cortexkit/aft-pi", "Publish @cortexkit/aft (unified CLI)",
            "Create GitHub Release", "Post to Discord",
        ])
        tag = "refs/tags/v1.2.3"
        self.assertTrue(holds(TAG_PUBLISH_GUARD, event="push", ref=tag))
        for ref in ("refs/heads/main", tag):
            for rehearse in (False, True):
                self.assertFalse(holds(TAG_PUBLISH_GUARD, event="workflow_dispatch", ref=ref, rehearse=rehearse))
        self.assertFalse(holds(TAG_PUBLISH_GUARD, event="schedule"))

    def test_a_tag_and_a_rehearsal_of_publishing_build_nothing(self):
        publishing = {"tested-run", "build-js-packages", *PUBLISH_JOBS}
        tag = {"event": "push", "ref": "refs/tags/v1.2.3"}
        self.assertEqual(jobs_that_run(self.jobs, **tag), publishing | {"gate", "discord-announce"})
        self.assertEqual(jobs_that_run(self.jobs, event="workflow_dispatch", rehearse=True), publishing)
        building = set(self.jobs) - publishing - {"gate", "discord-announce"} | {"build-js-packages"}
        self.assertIn("rehearse-publish", building)
        for event in ("workflow_dispatch", "schedule"):
            self.assertEqual(jobs_that_run(self.jobs, event=event), building, event)
        self.assertEqual(self.workflow["on"]["workflow_dispatch"]["inputs"]["rehearse_publishing"]["default"], "false")
        self.assertNotIn("cancel-failed-tag-builds", self.jobs)
        # Each of these must stop every publication.
        for failed in ("gate", "tested-run", "build-js-packages"):
            with self.subTest(failed=failed):
                self.assertFalse(jobs_that_run(self.jobs, failed={failed}, **tag) & {*PUBLISH_JOBS, "discord-announce"})
        self.assertNotIn("publish-npm", jobs_that_run(self.jobs, failed={"github-release"}, **tag))
        self.assertLessEqual({"github-release", "publish-npm"}, jobs_that_run(self.jobs, failed={"publish-crates"}, **tag))

    def test_publishing_takes_every_file_from_the_tested_run(self):
        finder = self.jobs["tested-run"]
        self.assertEqual(finder["permissions"], {"contents": "read", "actions": "read"})
        self.assertNotIn("needs", finder)
        steps = {step.get("id"): step for step in finder["steps"]}
        self.assertEqual(finder["steps"][0]["with"], {"fetch-depth": "0"})
        self.assertEqual(steps["tested"]["run"], 'python3 scripts/release-tested-run.py --commit "$GITHUB_SHA" --tag "$RELEASE_TAG"')
        self.assertEqual(finder["outputs"], {
            "run_id": "${{ steps.tested.outputs.run_id }}", "commit": "${{ steps.tested.outputs.commit }}",
            "tag": "${{ steps.version.outputs.tag }}",
        })
        published = set()
        for name in ("github-release", "publish-npm"):
            job = self.jobs[name]
            self.assertEqual(job["permissions"]["actions"], "read")
            self.assertEqual(job["env"], {"TESTED_COMMIT": TESTED_COMMIT, "RELEASE_TAG": "${{ needs.tested-run.outputs.tag }}"})
            for step in job["steps"]:
                with self.subTest(job=name, step=step.get("name")):
                    self.assertNotIn("github.sha", json.dumps(step))
                    if step.get("uses", "").startswith("actions/download-artifact@"):
                        self.assertEqual(step["with"] | FROM_TESTED_RUN, step["with"])
                        artifact = step["with"].get("name") or step["with"]["pattern"]
                        published.add(artifact.replace(TESTED_COMMIT, "COMMIT"))
                    if "unpack-published" in step.get("run", ""):
                        self.assertIn('unpack-published --commit "$TESTED_COMMIT" --target', step["run"])
        self.assertEqual(self.jobs["publish-npm"]["permissions"]["id-token"], "write")
        # The script asks for exactly the files that these jobs download.
        needed = needed_artifacts("COMMIT")
        for artifact in published:
            self.assertTrue(any(fnmatch.fnmatchcase(name, artifact) for name in needed), artifact)
        for name in needed:
            self.assertTrue(any(fnmatch.fnmatchcase(name, artifact) for artifact in published), name)

    def test_a_failed_mac_app_smoke_blocks_installer_assets_and_packaging_rehearsal(self):
        event = {"event": "workflow_dispatch"}
        self.assertLessEqual({"installer-assets", "rehearse-publish"}, jobs_that_run(self.jobs, **event))
        for job in ("e2e-darwin-arm64", "e2e-darwin-x64"):
            with self.subTest(job=job):
                started = jobs_that_run(self.jobs, failed={job}, **event)
                self.assertIn(job, started)
                self.assertFalse(started & {"installer-assets", "rehearse-publish"})

    def test_files_for_publishing_outlive_a_manual_run_by_14_days(self):
        days = {}
        for job in self.runner_jobs.values():
            for step in release_steps(job):
                if step.get("uses", "").startswith("actions/upload-artifact@"):
                    kept = step["with"].get("retention-days", "")
                    manual = re.fullmatch(r"\$\{\{ github\.event_name == 'schedule' && \d+ \|\| (\d+) \}\}", kept)
                    for arch in ("arm64", "x64"):
                        name = step["with"]["name"].replace("${{ matrix.arch }}", arch).replace("${{ github.sha }}", "COMMIT")
                        days[name] = int(manual[1] if manual else kept or 0)
        for name in needed_artifacts("COMMIT"):
            with self.subTest(artifact=name):
                self.assertGreaterEqual(days[name], 14)

    def test_publishing_rehearsal_runs_the_release_steps_with_dry_runs(self):
        dry = {step["name"]: step for name in PUBLISH_JOBS for step in self.jobs[name]["steps"]
               if step.get("name", "").startswith("Rehearse ")}
        self.assertEqual(set(dry), {"Rehearse crates.io publishing", "Rehearse publishing every npm package", "Rehearse the GitHub release"})
        for name, step in dry.items():
            self.assertEqual(step["if"], REHEARSE_PUBLISHING, name)
        self.assertEqual(dry["Rehearse crates.io publishing"]["run"],
                         "cargo publish --dry-run --locked " + " ".join(f"-p {name}" for name in RELEASE_CRATES))
        # Run the actual loops, with a shell function in npm's place.
        with tempfile.TemporaryDirectory() as folder:
            packages = ("aft-bridge", "opencode-plugin", "pi-plugin", "aft-cli")
            for package in packages:
                (Path(folder) / "packages" / package).mkdir(parents=True)
            result = subprocess.run(["bash", "-e", "-c", 'npm() { echo "${PWD##*/packages/}|$*"; };\n' + dry["Rehearse publishing every npm package"]["run"]],
                                    cwd=folder, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        flags = "publish --dry-run --access public --provenance"
        calls = [line.split("|")[1] for line in result.stdout.splitlines()]
        self.assertCountEqual(calls[:6], [f"{flags} packages/npm/{platform}" for platform in PLATFORMS])
        self.assertEqual(result.stdout.splitlines()[6:], [f"{package}|{flags}" for package in packages])
        # Every other step of these jobs runs in a rehearsal as on a tag, apart from
        # the version sync, which has no tag to read.
        for name in PUBLISH_JOBS:
            for step in self.jobs[name]["steps"]:
                if "if" in step and step["if"] != REHEARSE_PUBLISHING:
                    self.assertEqual(step["if"], TAG_PUBLISH_GUARD)
                    self.assertTrue(step["name"].startswith("Publish ") or step["name"] in ("Create GitHub Release", "Sync versions from tag"), step["name"])

    def test_all_jobs_have_explicit_budgets_and_builds_have_measured_headroom(self):
        for name, job in self.runner_jobs.items():
            with self.subTest(job=name):
                self.assertGreater(int(job["timeout-minutes"]), 0)
                self.assertLessEqual(int(job["timeout-minutes"]), 360)
        peaks = {
            "darwin-arm64": 16.4, "darwin-x64": 18.3,
            "linux-arm64": 27.2, "linux-x64": 25.4,
            # Hosted rehearsal timings; x64 ran out of commit space after 74 minutes.
            "win32-arm64": 55.2, "win32-x64": 74.0,
        }
        for platform, minutes in peaks.items():
            with self.subTest(platform=platform):
                job = self.runner_jobs[f"build-{platform}"]
                self.assertGreaterEqual(int(job["timeout-minutes"]), 2 * minutes)

    def test_scheduled_internal_transfers_have_short_retention(self):
        uploads = []
        for name, job in self.runner_jobs.items():
            if name not in self.macos["jobs"] and "github.event_name == 'push'" in job.get("if", ""):
                continue
            uploads.extend(step for step in release_steps(job) if step.get("uses", "").startswith("actions/upload-artifact@"))
        self.assertGreater(len(uploads), 0)
        for step in uploads:
            with self.subTest(artifact=step["with"]["name"]):
                # People install a rehearsal's finished package, so it outlives the transfers.
                expected = "14" if step["with"]["name"] == "installer-assets" else "${{ github.event_name == 'schedule' && 2 || 90 }}"
                self.assertEqual(step["with"]["retention-days"], expected)

    def test_crates_dry_run_selects_all_siblings_together_and_verifies_them(self):
        steps = self.rehearsal["steps"]
        sync = next(step["run"] for step in steps if step.get("name") == "Set an unpublished rehearsal version")
        self.assertIn("-rehearsal.${process.env.GITHUB_RUN_NUMBER}.${process.env.GITHUB_RUN_ATTEMPT}", sync)
        self.assertIn('node scripts/version-sync.mjs "$version"', sync)
        self.assertIn("cargo update -w", sync)
        self.assertNotIn("--offline", sync)
        self.assertIn("dtolnay/rust-toolchain@1.100.1", [step.get("uses") for step in steps])
        publish = next(step["run"] for step in steps if step.get("name") == "Rehearse crates.io publishing")
        self.assertEqual(
            publish,
            "cargo publish --dry-run --locked --allow-dirty " + " ".join(f"-p {name}" for name in RELEASE_CRATES),
        )
        self.assertNotIn("--no-verify", publish)
        materialize = next(step["run"] for step in steps if step.get("name") == "Materialize crate archives for inspection")
        self.assertEqual(
            materialize,
            "cargo package --locked --allow-dirty --no-verify " + " ".join(f"-p {name}" for name in RELEASE_CRATES),
        )
        names = [step.get("name") for step in steps]
        self.assertLess(names.index("Rehearse crates.io publishing"), names.index("Materialize crate archives for inspection"))
        self.assertLess(names.index("Materialize crate archives for inspection"), names.index("Check packaged crate sizes"))

    def test_npm_rehearsal_prepares_the_same_ten_packages_and_tested_binaries(self):
        published = self.jobs["publish-npm"]
        def transfers(job):
            return [{key: value.replace(TESTED_COMMIT, "${{ github.sha }}") for key, value in step["with"].items() if key not in FROM_TESTED_RUN}
                    for step in job["steps"] if step.get("uses") == "actions/download-artifact@v4"]
        self.assertEqual(transfers(self.rehearsal), transfers(published))
        for step_name in ("Verify tested macOS binary for npm", "Verify signed macOS x64 binary for npm",
                          "Verify tested Windows binary for npm", "Verify tested Linux binary for npm"):
            real = next(step["run"] for step in published["steps"] if step.get("name") == step_name)
            dry = next(step["run"] for step in self.rehearsal["steps"] if step.get("name") == step_name)
            self.assertEqual(dry, real.replace('--commit "$TESTED_COMMIT" ', ""))
        run = commands(self.rehearsal)
        self.assertIn("bun run --cwd packages/aft-bridge build", run)
        self.assertIn("bun run --filter '*' build", run)
        self.assertIn("node scripts/validate-packages.mjs --check-platform-packs", run)
        pack = next(step["run"] for step in self.rehearsal["steps"] if step.get("name") == "Rehearse every npm package")
        expected = [f"./packages/npm/{platform}" for platform in PLATFORMS if not platform.startswith("win32-")]
        expected += [f"./packages/{package}" for package in ("aft-bridge", "opencode-plugin", "pi-plugin", "aft-cli")]
        # Execute the actual loops with a shell function instead of calling npm.
        result = subprocess.run(["bash", "-e", "-c", 'npm() { printf "%s %s %s\\n" "$1" "$2" "$3"; };\n' + pack], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [f"pack --dry-run {package}" for package in expected])

    def test_rehearsal_requires_verified_installer_archives(self):
        self.assertIn("installer-assets", self.rehearsal["needs"])
        steps = self.jobs["installer-assets"]["steps"]
        verify = next(step for step in steps if step.get("name") == "Assemble and verify installer release assets")
        upload = next(step for step in steps if step.get("with", {}).get("name") == "installer-assets")
        self.assertIn('python3 scripts/release-installer-assets.py assemble installer-assets release-assets '
                      '--rehearsal --macos-app "$AFT_MACOS_APP"', verify["run"].splitlines())
        self.assertLess(steps.index(verify), steps.index(upload))
        for step in (verify, upload):
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)

    def test_glibc_audit_uses_both_cross_release_outputs(self):
        for platform, target in (("linux-x64", "x86_64-unknown-linux-gnu"), ("linux-arm64", "aarch64-unknown-linux-gnu")):
            job = self.jobs[f"build-{platform}"]
            self.assertIn(f"cross build --release --target {target}", commands(job))
            cross = next(step for step in job["steps"] if step.get("name") == "Install cross")
            self.assertEqual(cross["with"]["tool"], "cross@0.2.5")
        steps = {step.get("name"): step.get("run") for step in self.rehearsal["steps"]}
        self.assertEqual(
            steps["Audit Linux glibc floor"],
            "python3 scripts/check-glibc-floor.py packages/npm/linux-x64/bin/aft packages/npm/linux-arm64/bin/aft",
        )

    def test_glibc_audit_reuses_the_normal_linux_tests_binary(self):
        unit = parser.parse_workflow(str(ROOT / ".github/workflows/_unit-suite.yml"))
        steps = unit["jobs"]["unit-linux"]["steps"]
        index = next(i for i, step in enumerate(steps) if step.get("name") == "Check Linux glibc imports")
        self.assertEqual(steps[index - 1]["run"], "cargo build --features wasm-grammars -p agent-file-tools")
        self.assertEqual(steps[index]["run"], "python3 scripts/check-glibc-floor.py --native-ci target/debug/aft")

    def test_crate_size_check_accepts_small_archives_and_rejects_limit_or_missing_crates(self):
        script = inline_python(self.rehearsal, "Check packaged crate sizes")
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as temporary:
            target = Path(temporary)
            directory = target / "package"
            directory.mkdir()
            packages = [{"name": name, "version": REHEARSAL_VERSION} for name in RELEASE_CRATES]
            files = [directory / f"{package['name']}-{package['version']}.crate" for package in packages]
            for file in files:
                write_rehearsal_crate(file)
            metadata = json.dumps({"target_directory": str(target), "packages": packages})
            with mock.patch("subprocess.check_output", return_value=metadata):
                exec(script, {})
                upper = directory / f"agent-file-tools-{REHEARSAL_VERSION}.crate"
                write_rehearsal_crate(upper, pin=REHEARSAL_VERSION)
                with self.assertRaisesRegex(SystemExit, "must require aft-engine =" + re.escape(REHEARSAL_VERSION)):
                    exec(script, {})
                write_rehearsal_crate(upper)
                for name in ("agent-file-tools", "aft-parse", "aft-edit", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install", "aft-engine", "aft-tools", "aft-subc"):
                    archive = next(file for file in files if file.name.startswith(name + "-"))
                    for size in (10 * 1024 * 1024, 10 * 1024 * 1024 + 1):
                        with self.subTest(package=name, size=size):
                            with archive.open("wb") as contents:
                                contents.truncate(size)
                            with self.assertRaisesRegex(SystemExit, "must be under 10485760 bytes"):
                                exec(script, {})
                    archive.unlink()
                    with self.assertRaisesRegex(AssertionError, name):
                        exec(script, {})
                    write_rehearsal_crate(archive)

    def test_crate_size_check_finds_multi_package_archives_and_checks_every_copy(self):
        script = inline_python(self.rehearsal, "Check packaged crate sizes")
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as temporary:
            target = Path(temporary)
            packages = [{"name": name, "version": REHEARSAL_VERSION} for name in RELEASE_CRATES]
            metadata = json.dumps({"target_directory": str(target), "packages": packages})
            with mock.patch("subprocess.check_output", return_value=metadata):
                copies = []
                for folder in ("tmp-crate", "tmp-registry"):
                    directory = target / "package" / folder
                    directory.mkdir(parents=True)
                    for package in packages:
                        archive = directory / f"{package['name']}-{package['version']}.crate"
                        write_rehearsal_crate(archive)
                        if package["name"] == "agent-file-tools":
                            copies.append(archive)
                exec(script, {})
                with copies[-1].open("wb") as archive:
                    archive.truncate(10 * 1024 * 1024)
                with self.assertRaisesRegex(SystemExit, "must be under 10485760 bytes"):
                    exec(script, {})
                for archive in copies:
                    archive.unlink()
                (target / "package" / "agent-file-tools-0.1.0.crate").write_bytes(b"stale")
                with self.assertRaisesRegex(AssertionError, "missing packaged crates: agent-file-tools"):
                    exec(script, {})
                for archive in target.rglob("*.crate"):
                    archive.unlink()
                with self.assertRaisesRegex(AssertionError, "missing packaged crates:.*aft-secret-rules.*aft-store.*aft-tokenizer.*agent-file-tools"):
                    exec(script, {})


if __name__ == "__main__":
    unittest.main()
