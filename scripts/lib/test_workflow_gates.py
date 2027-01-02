#!/usr/bin/env python3
"""Unit tests for GitHub Actions workflow policies."""

from __future__ import annotations

from collections import Counter
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import re
import runpy
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
import unittest.mock
import zipfile


MODULE_PATH = Path(__file__).with_name("workflow-gates.py")
SPEC = importlib.util.spec_from_file_location("workflow_gates", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
workflow_gates = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(workflow_gates)

WORKFLOW_TEXT = (
    Path(__file__).resolve().parents[2] / ".github/workflows/_unit-suite.yml"
).read_text()
GATE_TEXT = (Path(__file__).resolve().parents[2] / "scripts/rust-test-gate.sh").read_text()
PROOF_TEXT = (Path(__file__).resolve().parents[2] / "scripts/rust-test-inventory-proof.py").read_text()
WINDOWS_UNIT_RUNNER = "${{ inputs.windows_arm64_only && 'windows-11-arm' || 'windows-2025' }}"
WINDOWS_ARCHIVE_ARTIFACT = "${{ runner.arch == 'ARM64' && 'windows-arm64' || 'windows' }}-nextest-archive"
WINDOWS_UNIT_RUST_TARGET = "${{ runner.arch == 'ARM64' && 'aarch64-pc-windows-msvc' || 'x86_64-pc-windows-msvc' }}"
NATIVE_STATE_SETUP = {"uses": "./.github/actions/native-ci-state"}
WINDOWS_UNIT_NATIVE_STATE_SETUP = {**NATIVE_STATE_SETUP, "with": {"rust-target": WINDOWS_UNIT_RUST_TARGET}}
SKIP_ON_ARM64 = "!inputs.windows_arm64_only && "
ARTIFACT_PREFIX = "${{ env.AFT_CI_ARTIFACT_PREFIX }}"
SOAK_BUN_CACHE = "${{ env.AFT_CI_CACHE_READ_ONLY == 'true' && 'true' || inputs.no-cache }}"


ENGINE_SOURCE_AUDIT = re.compile(
    r'cargo test --locked --workspace --no-run --features wasm-grammars,test-hooks --message-format=json'
    r'(?: --config "\$LIBTEST_CARGO_CONFIG")? > "(?P<json>\$(?:env:)?RUNNER_TEMP/aft-engine-build\.jsonl)"\n'
    r'python(?:3)? crates/aft-engine/checks/source-inputs\.py "(?P=json)"'
)


def cargo_test_execution_lines(run: str) -> list[str]:
    lines = run.splitlines()
    return [line for i, line in enumerate(lines) if "cargo test" in line
            and not ENGINE_SOURCE_AUDIT.fullmatch("\n".join(lines[i:i + 2]))]


def workflow_job(job_id: str) -> str:
    match = re.search(
        rf"(?ms)^  {re.escape(job_id)}:\n(.*?)(?=^  [a-z0-9_-]+:\n|\Z)",
        WORKFLOW_TEXT,
    )
    if match is None:
        raise AssertionError(f"workflow job {job_id!r} is missing")
    return match.group(1)


# Match Cargo invocations in shell steps, including the repository's indirect
# entry points. Keep the wrapper list current when CI adds a Cargo runner.
CARGO_STEP = re.compile(
    r"(?<![\w.-])(?:cargo(?:\.exe)?(?:[ \t]+\+\S+)?|cargo-nextest(?:\.exe)?|cross)[ \t]+"
    r"(?:build|check|clippy|doc|fetch|fmt|install|list|locate-project|metadata|nextest|"
    r"package|publish|run|rustc|test|tree|update|verify-project|[bcrt]|-[vV]|--config|--version)\b"
    r"|(?:scripts|checks)/(?:check-(?:crate-source-paths\.py|path-deps\.py|secret-test-fake\.sh|"
    r"shell-registration\.py)|ci-(?:real-daemon-tests\.sh|deps-cache\.py|timing-tests\.py)|dependency-direction\.py|"
    r"grammar-ci(?:\.py|-check\.sh)|publish-crates\.sh|rust-test-gate\.sh|rust-test-inventory-proof\.py)\b"
    r"|\bbun run (?:build:all|build:rust|format(?::check)?|test:rust)(?![\w:-])"
)
CARGO_INCREMENTAL = "CARGO_INCREMENTAL"


def cargo_incremental_violations(workflow: dict, actions: dict) -> list[str]:
    def cargo_steps(steps, inherited, ancestors=()):
        for step in steps:
            effective = (step.get("env") or {}).get(CARGO_INCREMENTAL, inherited)
            run = step.get("run") or ""
            if CARGO_STEP.search(run):
                yield " -> ".join((*ancestors, step.get("name") or run.splitlines()[0])), effective
            action = (step.get("uses") or "").removeprefix("./")
            # The crates retry job checks its automation out under this path.
            action = action.removeprefix("automation/")
            if action in actions:
                if action in ancestors:
                    raise AssertionError(f"recursive composite action: {action}")
                yield from cargo_steps(actions[action], effective, (*ancestors, action))

    # A reusable workflow has its own env, not the caller's. Each workflow is
    # scanned on its own, while local composite actions inherit the calling step.
    workflow_value = (workflow.get("env") or {}).get(CARGO_INCREMENTAL)
    violations = []
    for job_id, job in workflow["jobs"].items():
        job_value = (job.get("env") or {}).get(CARGO_INCREMENTAL, workflow_value)
        for step, effective in cargo_steps(job.get("steps") or [], job_value):
            if job_value != "0":
                violations.append(f"{job_id}: set CARGO_INCREMENTAL=0 in job or workflow env ({step})")
                break
            if effective != "0":
                violations.append(f"{job_id}: {step} overrides CARGO_INCREMENTAL=0")
    return violations


class CargoIncrementalWorkflowTests(unittest.TestCase):
    def test_cargo_jobs_disable_incremental_compilation(self) -> None:
        root = Path(__file__).resolve().parents[2]
        github = root / ".github"
        actions = {}
        violations = []
        for pattern in ("action.yml", "action.yaml"):
            for path in (github / "actions").rglob(pattern):
                runs = workflow_gates.parse_workflow(str(path))["runs"]
                if runs.get("using") == "composite":
                    actions[path.parent.relative_to(root).as_posix()] = runs["steps"]
        for path in sorted((github / "workflows").glob("*.y*ml")):
            workflow = workflow_gates.parse_workflow(str(path))
            violations.extend(f"{path.name}: {issue}" for issue in cargo_incremental_violations(workflow, actions))
        self.assertEqual(violations, [], "\n".join(violations))

    def test_finds_cargo_steps_in_local_composites_and_checks_env_precedence(self) -> None:
        actions = {
            ".github/actions/outer": [{"uses": "./.github/actions/inner"}],
            ".github/actions/inner": [{"run": "bash ../automation/scripts/publish-crates.sh"}],
        }
        direct = {"run": "time cargo +stable build", "env": {CARGO_INCREMENTAL: "0"}}
        composite: dict = {"uses": "./.github/actions/outer"}
        workflow = {"jobs": {"build": {"steps": [direct]}, "publish": {"steps": [composite]}}}
        self.assertEqual([issue.split(":")[0] for issue in cargo_incremental_violations(workflow, actions)],
                         ["build", "publish"])

        workflow["jobs"]["build"]["env"] = {CARGO_INCREMENTAL: "0"}
        self.assertRegex(cargo_incremental_violations(workflow, actions)[0], r"^publish: set CARGO_INCREMENTAL=0")
        workflow["env"] = {CARGO_INCREMENTAL: "0"}
        self.assertEqual(cargo_incremental_violations(workflow, actions), [])
        workflow["jobs"]["build"]["env"] = {CARGO_INCREMENTAL: "1"}
        self.assertRegex(cargo_incremental_violations(workflow, actions)[0], r"^build: set CARGO_INCREMENTAL=0")
        workflow["jobs"]["build"]["env"][CARGO_INCREMENTAL] = "0"
        composite["env"] = {CARGO_INCREMENTAL: "1"}
        self.assertRegex(cargo_incremental_violations(workflow, actions)[0], r"^publish: .* overrides CARGO_INCREMENTAL=0")


class BunSetupWorkflowTests(unittest.TestCase):
    # Workflows install Bun through the local retry wrapper so a transient
    # runner failure while unpacking the archive retries once instead of
    # failing the job. The wrapper forwards its inputs to the pinned
    # upstream action, so this checks the wrapper call sites and the
    # wrapper definition separately.
    WRAPPER = "./.github/actions/setup-bun"
    # crates-retry.yml checks the repo out under automation/ instead of the
    # workspace root, so the wrapper resolves through that checkout there.
    # This is the only workflow where the automation-relative path is valid.
    CRATES_WRAPPER = "./automation/.github/actions/setup-bun"
    WRAPPERS = (WRAPPER, CRATES_WRAPPER)
    UPSTREAM = "oven-sh/setup-bun@v2"

    def test_setup_bun_uses_only_the_committed_version_file_and_workflow_token(self) -> None:
        root = Path(__file__).resolve().parents[2]
        github = root / ".github"
        pin = ".bun-version"
        self.assertRegex((root / pin).read_text().strip(), r"\A\d+\.\d+\.\d+\Z")
        definitions = {
            path: workflow_gates.parse_workflow(str(path))
            for directory in (github / "workflows", github / "actions")
            for pattern in ("*.yml", "*.yaml")
            for path in directory.rglob(pattern)
        }
        groups = {
            (path, name): job.get("steps", [])
            for path, config in definitions.items()
            for name, job in config.get("jobs", {"composite": config.get("runs", {})}).items()
        }
        wrapper_definitions = {
            key for key in groups
            if key[0].parent.name == "setup-bun" and key[0].name in ("action.yml", "action.yaml")
        }

        def ordered_steps(path, group, ancestors=(), through_wrapper=False):
            self.assertNotIn(path, ancestors, f"recursive composite action: {path}")
            for index, step in enumerate(groups[path, group]):
                yield (path, group, index), step, through_wrapper
                action = step.get("uses", "")
                if action.startswith("./.github/actions/"):
                    for name in ("action.yml", "action.yaml"):
                        nested = root / action / name
                        if (nested, "composite") in groups:
                            yield from ordered_steps(
                                nested, "composite", (*ancestors, path),
                                through_wrapper or action == self.WRAPPER,
                            )
                            break

        setup_action = "oven-sh/setup-bun@"
        expected_sites = {
            (path, group, index)
            for (path, group), steps in groups.items()
            for index, step in enumerate(steps)
            if step.get("uses", "").startswith(setup_action)
        } - {
            (path, group, index)
            for path, group in wrapper_definitions
            for index, step in enumerate(groups[path, group])
            if step.get("uses", "").startswith(setup_action)
        }
        # No workflow may run the upstream action directly: every setup goes
        # through the retry wrapper. Composite actions keep their own direct
        # uses, checked in the caller's job like any other nested setup.
        direct = sorted(
            (path, group, index)
            for (path, group), steps in groups.items()
            for index, step in enumerate(steps)
            if step.get("uses", "") == self.UPSTREAM
            and path.is_relative_to(github / "workflows")
        )
        self.assertEqual(direct, [], "workflows must set up Bun through the retry wrapper")
        wrapper_sites = {
            (path, group, index)
            for (path, group), steps in groups.items()
            for index, step in enumerate(steps)
            if step.get("uses", "") in self.WRAPPERS
            and path.is_relative_to(github / "workflows")
        }
        crates_wrapper_sites = {
            site for site in wrapper_sites
            if groups[site[0], site[1]][site[2]].get("uses", "") == self.CRATES_WRAPPER
        }
        self.assertTrue(
            all(path == github / "workflows/crates-retry.yml" for path, _, _ in crates_wrapper_sites),
            "the automation-relative wrapper path is only valid where the repo is checked out under automation/",
        )
        workflow_refs = {
            "",
            "${{ github.sha }}",
            # Landing policy validates the original PR head when there is one.
            "${{ github.event.pull_request.head.sha || github.sha }}",
        }
        seen_sites = set()
        checked_wrapper_sites = set()
        for path, job in groups:
            if not path.is_relative_to(github / "workflows"):
                continue
            checkout_pins = set()
            # Composite steps use the caller's workspace and earlier checkouts.
            # Steps nested in the retry wrapper forward `${{ inputs.* }}`, so
            # their inputs are checked on the wrapper definition instead.
            for site, step, through_wrapper in ordered_steps(path, job):
                action = step.get("uses", "")
                inputs = step.get("with") or {}
                if action.startswith("actions/checkout@"):
                    checkout_pin = PurePosixPath(inputs.get("path", ".")) / pin
                    checkout_pins.discard(checkout_pin)
                    # Do not rely on a checkout of another repository or an
                    # arbitrary ref such as a release tag that predates the pin.
                    if (
                        not step.get("if")
                        and not inputs.get("sparse-checkout")
                        and inputs.get("repository", "${{ github.repository }}") == "${{ github.repository }}"
                        and inputs.get("ref", "") in workflow_refs
                    ):
                        checkout_pins.add(checkout_pin)
                if action in self.WRAPPERS:
                    checked_wrapper_sites.add(site)
                    with self.subTest(workflow=path.relative_to(root), job=job, step=site):
                        self.assertNotIn("bun-version", inputs, "direct versions, including latest, override .bun-version")
                        self.assertNotIn("bun-download-url", inputs, "custom URLs bypass the shared version pin")
                        self.assertEqual(inputs.get("token"), "${{ github.token }}")
                        self.assertIn(
                            PurePosixPath(inputs.get("bun-version-file") or ""), checkout_pins,
                            f"Bun must read {pin} from a preceding checkout of the workflow source; "
                            f"valid paths: {[str(p) for p in sorted(checkout_pins)]}",
                        )
                elif action.startswith(setup_action) and not through_wrapper:
                    seen_sites.add(site)
                    with self.subTest(workflow=path.relative_to(root), job=job, step=site):
                        self.assertNotIn("bun-version", inputs, "direct versions, including latest, override .bun-version")
                        self.assertNotIn("bun-download-url", inputs, "custom URLs bypass the shared version pin")
                        self.assertEqual(inputs.get("token"), "${{ github.token }}")
                        self.assertIn(
                            PurePosixPath(inputs.get("bun-version-file") or ""), checkout_pins,
                            f"Bun must read {pin} from a preceding checkout of the workflow source; "
                            f"valid paths: {[str(p) for p in sorted(checkout_pins)]}",
                        )
        self.assertTrue(expected_sites, "no Bun setup sites found")
        self.assertEqual(seen_sites, expected_sites, "a Bun setup site was not checked in its caller's job")
        self.assertTrue(wrapper_sites, "no Bun setup wrapper sites found")
        self.assertEqual(
            checked_wrapper_sites, wrapper_sites,
            "a wrapper call site was not checked in its caller's job",
        )

    def test_setup_bun_wrapper_retries_the_pinned_upstream_action(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = workflow_gates.parse_workflow(str(root / ".github/actions/setup-bun/action.yml"))
        declared = action.get("inputs", {})
        self.assertEqual(set(declared), {"bun-version", "bun-version-file", "no-cache", "token"})
        # An input passed through `with:` replaces the inner action's default
        # even when empty, so each default repeats oven-sh/setup-bun's own.
        upstream_defaults = {
            "bun-version": "",
            "bun-version-file": "",
            "no-cache": "false",
            "token": "${{ github.token }}",
        }
        for name, spec in declared.items():
            with self.subTest(input=name):
                self.assertEqual(spec.get("default"), upstream_defaults[name])
        self.assertEqual(action["runs"]["using"], "composite")
        steps = action["runs"]["steps"]
        self.assertEqual(len(steps), 2)
        first, second = steps
        for step in steps:
            with self.subTest(step=step.get("name")):
                self.assertEqual(step["uses"], self.UPSTREAM)
                self.assertEqual(step.get("with"), {
                    "bun-version": "${{ inputs.bun-version }}",
                    "bun-version-file": "${{ inputs.bun-version-file }}",
                    "no-cache": SOAK_BUN_CACHE,
                    "token": "${{ inputs.token }}",
                })
        self.assertEqual(first.get("id"), "attempt-1")
        self.assertTrue(first.get("continue-on-error"), "the first attempt must not fail the job before the retry")
        self.assertEqual(
            second.get("if"), "${{ !cancelled() && steps.attempt-1.outcome == 'failure' }}",
        )
        self.assertNotIn("continue-on-error", second, "a failed retry must fail the job")


class ReleaseMacMiniWindowTests(unittest.TestCase):
    def setUp(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/release.yml"
        self.jobs = workflow_gates.parse_workflow(str(path))["jobs"]

    def test_scheduled_gate_samples_utc_once_and_reports_skipped_checks(self) -> None:
        gate = self.jobs["mac-mini-window"]
        self.assertEqual(gate["if"], "github.event_name != 'push' && !inputs.rehearse_publishing")
        self.assertEqual(gate["runs-on"], "ubuntu-latest")
        self.assertNotIn("needs", gate)
        self.assertEqual(gate["outputs"]["allowed"], "${{ steps.window.outputs.allowed }}")
        script = next(step["run"] for step in gate["steps"] if step.get("id") == "window")
        fake_date = '''date() {
  printf '%s\\n' "$*" >> "$DATE_CALLS"
  printf '%s\\n' "$STARTED_AT"
}
'''
        cases = [
            ("schedule", "00:59", "false"),
            ("schedule", "01:00", "true"),
            ("schedule", "05:59", "true"),
            ("schedule", "06:00", "false"),
            ("schedule", "19:34", "false"),
            ("workflow_dispatch", "19:34", "true"),
        ]
        for event, timestamp, expected in cases:
            with self.subTest(event=event, timestamp=timestamp), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                output, summary, calls = (root / name for name in ("output", "summary", "calls"))
                env = dict(os.environ, GITHUB_EVENT_NAME=event, STARTED_AT=timestamp, DATE_CALLS=str(calls),
                           GITHUB_OUTPUT=str(output), GITHUB_STEP_SUMMARY=str(summary))
                subprocess.run(["bash", "-eo", "pipefail", "-c", fake_date + script], env=env, check=True)
                if event == "schedule":
                    self.assertEqual(calls.read_text().splitlines(), ["-u +%H:%M"])
                else:
                    self.assertFalse(calls.exists())
                self.assertEqual(output.read_text(), f"allowed={expected}\n")
                if expected == "true":
                    self.assertFalse(summary.exists())
                else:
                    line, = summary.read_text().splitlines()
                    self.assertTrue(line.startswith(
                        f"Mac mini builds skipped: scheduled run started at {timestamp}Z, outside 01:00-06:00 UTC."
                    ))
                    self.assertIn("macOS E2E and the full packaging rehearsal", line)

    def test_mac_mini_call_needs_the_window_result_and_uses_the_allowlisted_ref(self) -> None:
        call = self.jobs["build-macos"]
        self.assertEqual(call["needs"], "mac-mini-window")
        self.assertEqual(call["if"], "needs.mac-mini-window.outputs.allowed == 'true'")
        self.assertEqual(call["uses"], "cortexkit/aft/.github/workflows/_release-macos.yml@main")
        self.assertNotIn("secrets", call)

    def test_all_reusable_jobs_reject_other_repositories_and_non_release_events(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/_release-macos.yml"
        workflow = workflow_gates.parse_workflow(str(path))
        self.assertEqual(set(workflow["on"]), {"workflow_call"})
        self.assertEqual(set(workflow["jobs"]), {"build-darwin-arm64", "build-darwin-x64"})
        for name, job in workflow["jobs"].items():
            with self.subTest(job=name):
                self.assertEqual(
                    job["if"],
                    "github.repository == 'cortexkit/aft' && "
                    "((github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')) || "
                    "github.event_name == 'schedule' || github.event_name == 'workflow_dispatch')",
                )


class ReleaseWindowsRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/release.yml"
        self.jobs = workflow_gates.parse_workflow(str(path))["jobs"]

    def test_narli_rehearsal_window_is_gone(self) -> None:
        # Windows release builds stay on GitHub-hosted runners, so the narli
        # rehearsal-window gate and every edge on it are gone.
        self.assertNotIn("narli-window", self.jobs)
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                needs = job.get("needs", [])
                if isinstance(needs, str):
                    needs = [needs]
                self.assertNotIn("narli-window", needs)
                self.assertNotIn("narli-window", job.get("if", ""))
                for step in job.get("steps", []):
                    self.assertNotIn("needs.narli-window", step.get("run", ""))

    def test_hosted_windows_jobs_run_without_gating_but_gate_artifact_consumers(self) -> None:
        narli = {name for name, job in self.jobs.items() if job.get("runs-on") == ["self-hosted", "narli"]}
        self.assertFalse(narli)
        for name in ("build-win32-arm64", "build-win32-x64", "e2e-win32-x64"):
            job = self.jobs[name]
            if name.startswith("build-"):
                self.assertNotIn("needs", job, name)
                # Only runs that publish, or rehearse that, go without a build.
                self.assertEqual(job["if"], "github.event_name != 'push' && !inputs.rehearse_publishing", name)
            else:
                self.assertNotIn("if", job, name)
        self.assertEqual(self.jobs["e2e-win32-x64"]["needs"], "build-win32-x64")
        rehearsal = self.jobs["rehearse-publish"]
        self.assertTrue({"build-win32-arm64", "build-win32-x64", "e2e-win32-x64"} <= set(rehearsal["needs"]))
        self.assertNotIn("always()", rehearsal["if"])

    def test_hosted_windows_jobs_do_not_acquire_or_release_machine_holds(self) -> None:
        for name in ("build-win32-arm64", "build-win32-x64", "e2e-win32-x64"):
            with self.subTest(job=name):
                job = self.jobs[name]
                steps = job["steps"]
                if name.startswith("build-"):
                    self.assertEqual(steps[0], {"uses": "actions/checkout@v5", "with": {"persist-credentials": "false"}})
                else:
                    self.assertEqual(steps[0], {"uses": "actions/checkout@v5"})
                self.assertFalse(any("narli-hold.ps1" in step.get("run", "") for step in steps))


class ReleaseDebugArtifactWorkflowTests(unittest.TestCase):
    def setUp(self):
        path = Path(__file__).resolve().parents[2] / ".github/workflows/release.yml"
        self.jobs = workflow_gates.parse_workflow(str(path))["jobs"]

    def test_linux_detaches_and_verifies_debug_before_shipping(self):
        for arch, target in (("x64", "x86_64"), ("arm64", "aarch64")):
            with self.subTest(arch=arch):
                steps = self.jobs[f"build-linux-{arch}"]["steps"]
                build = next(step for step in steps if step.get("name") == "Build")
                self.assertIn(f"cross build --release --target {target}-unknown-linux-gnu", build["run"])
                self.assertIn("profile.release.strip=false", build["run"])
                self.assertIn('profile.release.split-debuginfo="off"', build["run"])
                split_index = next(i for i, step in enumerate(steps) if step.get("name") == "Split and verify Linux debug symbols")
                self.assertIn("scripts/release-debug-symbols.py linux", steps[split_index]["run"])
                self.assertIn(f"aft-linux-{arch}-debug.zip", steps[split_index]["run"])
                uploads = [(i, step["with"]) for i, step in enumerate(steps) if step.get("uses") == "actions/upload-artifact@v4"]
                self.assertTrue(all(i > split_index for i, _ in uploads))
                debug = next(config for _, config in uploads if config["name"] == f"linux-{arch}-debug")
                self.assertEqual(debug["if-no-files-found"], "error")
                binary = next(config for _, config in uploads if "debug" not in config["name"])
                self.assertNotIn("debug", binary["path"])

    def test_windows_verifies_pdb_identity_before_shipping(self):
        for arch, target in (("x64", "x86_64"), ("arm64", "aarch64")):
            with self.subTest(arch=arch):
                steps = self.jobs[f"build-win32-{arch}"]["steps"]
                # The PDB must match the shipped aft.exe, so every release build of the
                # aft package keeps its symbols. Other binaries built in the job (the MXC
                # launcher) ship without a PDB and are not checked here.
                builds = [
                    step
                    for step in steps
                    if re.search(r"cargo (build|rustc) --release", step.get("run", ""))
                    and "-p agent-file-tools" in step["run"]
                ]
                self.assertTrue(builds)
                self.assertTrue(all("profile.release.strip=false" in step["run"] for step in builds))
                verify_index = next(i for i, step in enumerate(steps) if step.get("name") == "Verify and package Windows PDB")
                command = steps[verify_index]["run"]
                self.assertIn("scripts/release-debug-symbols.py windows", command)
                self.assertIn(f"{target}-pc-windows-msvc/release/aft.exe", command)
                self.assertIn("$env:AFT_CI_JOB_DIR/aft.pdb", command)
                self.assertIn(f"aft-windows-{arch}-pdb.zip", command)
                uploads = [(i, step["with"]) for i, step in enumerate(steps) if step.get("uses") == "actions/upload-artifact@v4"]
                self.assertTrue(all(i > verify_index for i, _ in uploads))
                pdb = next(config for _, config in uploads if config["name"] == f"windows-{arch}-pdb")
                self.assertEqual(pdb["if-no-files-found"], "error")

    def test_debug_archives_go_only_to_github_release_not_npm(self):
        steps = self.jobs["github-release"]["steps"]
        downloads = [step["with"] for step in steps if step.get("uses") == "actions/download-artifact@v4"]
        for pattern in ("linux-*-debug", "windows-*-pdb"):
            config = next(config for config in downloads if config.get("pattern") == pattern)
            self.assertEqual(config["path"], "release-assets")
            self.assertTrue(config["merge-multiple"])
        for job in ("publish-npm", "rehearse-publish"):
            for step in self.jobs[job]["steps"]:
                config = step.get("with", {})
                if step.get("uses") == "actions/download-artifact@v4":
                    self.assertNotIn("debug", config.get("name", ""))
                    self.assertNotIn("pdb", config.get("name", ""))


class InstallerReleaseAssetTests(unittest.TestCase):
    TARGETS = ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "windows-arm64", "windows-x64")
    TAG = "v99.8.7-rc.1"
    NOTICE = "THIRD-PARTY-NOTICES.md"
    NOTICE_ACTION = "cortexkit/commons/.github/actions/third-party-notices@"

    def setUp(self) -> None:
        self.root = Path(__file__).resolve().parents[2]
        scratch = self.root / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="release-manifest-", dir=scratch)
        self.addCleanup(temp.cleanup)
        self.workdir = Path(temp.name)
        self.script = self.root / "scripts/release-installer-assets.py"
        self.stage = self.workdir / "installer-assets"
        self.output = self.workdir / "release-assets"
        self.output.mkdir()

    def test_release_manifest_records_the_tested_binary_version_before_upload(self) -> None:
        workflow = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))
        steps = workflow["jobs"]["installer-assets"]["steps"]
        indexes = {step.get("name"): i for i, step in enumerate(steps)}
        package = indexes["Package alpha distribution zips"]
        assemble = indexes["Assemble and verify installer release assets"]
        self.assertLess(indexes["Verify tested Linux binary for the installer"], package)
        self.assertLess(package, assemble)
        self.assertLess(assemble, indexes["Upload installer assets"])

        binary = self.output / "aft-linux-x64"
        self.write_program(binary, {"aft.db": 41, "backup_meta": 6, "bash_task": 7, "search": 4})
        self.stage_assets(linux_x64_payload=binary.read_bytes())
        (self.workdir / "scripts").mkdir()
        shutil.copy(self.script, self.workdir / "scripts")
        (self.workdir / "docs/module").mkdir(parents=True)
        shutil.copy(self.root / "docs/module/aft.md", self.workdir / "docs/module")
        shutil.copy(self.root / "causes-aft.json", self.workdir)
        def assemble_for(event: str, ref: str) -> subprocess.CompletedProcess:
            return subprocess.run(
                ["bash", "-e", "-c", steps[assemble]["run"]],
                cwd=self.workdir,
                env={**os.environ, "GITHUB_EVENT_NAME": event, "GITHUB_REF_NAME": ref, "AFT_MACOS_APP": "false"},
                capture_output=True,
                text=True,
            )

        # The manifest reports whatever version the program names. The tag that
        # publishes these files promises a version, so its run compares the two.
        for event, ref in (("workflow_dispatch", "main"), ("schedule", "main")):
            with self.subTest(event=event):
                for name in ("release-manifest.json", "module-aft.md", "module-aft.md.sha256", "causes-aft.json", "causes-aft.json.sha256"):
                    (self.output / name).unlink(missing_ok=True)
                result = assemble_for(event, ref)
                self.assertEqual(result.returncode, 0, result)
                self.check_assembled(binary)

        steps = workflow["jobs"]["github-release"]["steps"]
        names = [step.get("name") for step in steps]
        check = names.index("Check the version of the tested files")
        self.assertLess(names.index("Download installer assets"), check)
        self.assertLess(check, names.index("Create GitHub Release"))
        self.assertNotIn("if", steps[check])
        def check_for(tag: str) -> subprocess.CompletedProcess:
            return subprocess.run(["bash", "-e", "-c", steps[check]["run"]], cwd=self.workdir,
                                  env={**os.environ, "RELEASE_TAG": tag}, capture_output=True, text=True)
        self.assertEqual(check_for(self.TAG).returncode, 0, check_for(self.TAG))
        wrong = "release binary reports 'aft 99.8.7-rc.1', expected 'aft 99.8.8'"
        result = check_for("v99.8.8")
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(wrong, result.stderr)
        # The program is asked, too, not only the manifest beside it.
        manifest = self.output / "release-manifest.json"
        manifest.write_text(manifest.read_text().replace("99.8.7-rc.1", "99.8.8"))
        result = check_for("v99.8.8")
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(wrong, result.stderr)

    def check_assembled(self, binary: Path) -> None:
        self.assertEqual(
            {path.name for path in self.output.glob("ck-aft-*")},
            {f"ck-aft-{target}.zip{suffix}" for target in self.TARGETS for suffix in ("", ".sha256")},
        )
        # One notice file for each bare binary, with that binary's platform name.
        platforms = {target: target.replace("windows-", "win32-") for target in self.TARGETS}
        self.assertEqual(
            {path.name: path.read_text() for path in self.output.glob("THIRD-PARTY-NOTICES*")},
            {f"THIRD-PARTY-NOTICES-{platform}.md": f"{target} legal notices" for target, platform in platforms.items()},
        )
        manifest = json.loads((self.output / "release-manifest.json").read_text())
        self.assertRegex(manifest["requires_core"], r"^[0-9]+\.[0-9]+\.[0-9]+$")
        expected = subprocess.check_output([binary, "--version"], text=True).rstrip("\n")
        self.assertEqual(manifest["binaries"], {"ck-aft": {"reports": expected}})
        self.assertEqual(manifest["stores"], {"aft.db": 41})
        self.assertEqual(manifest["formats"], {"backup_meta": 6, "bash_task": 7})
        self.assertEqual(manifest["restore"], {"how": "nothing"})
        self.check_page()
        causes = (self.root / "causes-aft.json").read_bytes()
        self.assertEqual((self.output / "causes-aft.json").read_bytes(), causes)
        digest = hashlib.sha256(causes).hexdigest()
        self.assertEqual((self.output / "causes-aft.json.sha256").read_text(), f"{digest}  causes-aft.json\n")

    def check_page(self) -> None:
        source = (self.root / "docs/module/aft.md").read_text(encoding="utf-8").splitlines()
        page = (self.output / "module-aft.md").read_text(encoding="utf-8")
        self.assertEqual(page.splitlines(), [line for line in source if not line.startswith("[//]: #")])
        self.assertIn("\n### `/sandbox/profile/worker`\n", page)
        digest = hashlib.sha256(page.encode("utf-8")).hexdigest()
        self.assertEqual((self.output / "module-aft.md.sha256").read_text(), f"{digest}  module-aft.md\n")

    def test_assembly_refuses_a_program_that_reports_unusable_formats(self) -> None:
        complete = {"aft.db": 41, "backup_meta": 6, "bash_task": 7}
        binary = self.output / "aft-linux-x64"
        cases = [({k: v for k, v in complete.items() if k != name}, f"does not report: {name}") for name in complete]
        cases += [
            ({**complete, "aft.db": 0}, "stores.aft.db must be an integer from 1 to 2147483647"),
            ({**complete, "bash_task": "7"}, "formats.bash_task must be an integer from 1 to 2147483647"),
            ("none", "reports no stores object"),
        ]
        for stores, diagnostic in cases:
            with self.subTest(stores=stores):
                self.write_program(binary, stores)
                self.stage_assets(linux_x64_payload=binary.read_bytes())
                result = subprocess.run(
                    [sys.executable, self.script, "assemble", self.stage, self.output, "--tag", self.TAG],
                    capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 1, result)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual(list(self.output.glob("ck-aft-*")), [])

    def test_assembly_needs_a_tag_or_an_explicit_rehearsal_with_a_versioned_program(self) -> None:
        self.stage_assets()
        command = [sys.executable, self.script, "assemble", self.stage, self.output]
        result = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(result.returncode, 2, result)
        self.assertIn("one of the arguments --tag --rehearsal is required", result.stderr)
        binary = self.output / "aft-linux-x64"
        binary.write_text("#!/bin/sh\necho 'aft unknown'\n")
        binary.chmod(0o755)
        result = subprocess.run([*command, "--rehearsal"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn("release binary reports 'aft unknown', expected 'aft' and a version", result.stderr)

    def test_release_publishes_the_rehearsed_installer_assets_artifact(self) -> None:
        jobs = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]
        job = jobs["installer-assets"]
        # A manual run builds what a release publishes. The builds it needs don't
        # run for a tag, so neither does this job.
        self.assertEqual(
            job["if"],
            "needs.build-macos.outputs.darwin_arm64_hold_granted == 'true' && "
            "needs.build-macos.outputs.darwin_x64_hold_granted == 'true'",
        )
        self.assertNotIn("gate", job["needs"])
        self.assertEqual(job["permissions"], {"contents": "read"})
        self.assertNotIn("secrets.", json.dumps(job))
        upload = job["steps"][-1]
        self.assertEqual(upload["uses"], "actions/upload-artifact@v4")
        self.assertEqual(upload["with"]["name"], "installer-assets")
        self.assertEqual(upload["with"]["path"].split(), [
            "release-assets/ck-aft-*",
            "release-assets/module-aft.md",
            "release-assets/module-aft.md.sha256",
            "release-assets/causes-aft.json",
            "release-assets/causes-aft.json.sha256",
            "release-assets/release-manifest.json",
            "release-assets/THIRD-PARTY-NOTICES-*.md",
        ])
        self.assertEqual(upload["with"]["retention-days"], "14")
        self.assertEqual(upload["with"]["if-no-files-found"], "error")

        for name in ("github-release", "publish-crates"):
            self.assertIn("tested-run", jobs[name]["needs"])
        steps = jobs["github-release"]["steps"]
        names = [step.get("name") for step in steps]
        download = names.index("Download installer assets")
        self.assertEqual(steps[download]["with"], {
            "run-id": "${{ needs.tested-run.outputs.run_id }}", "github-token": "${{ github.token }}",
            "name": "installer-assets", "path": "release-assets",
        })
        self.assertLess(download, names.index("Create GitHub Release"))
        for name, other in jobs.items():
            if name == "installer-assets":
                continue
            with self.subTest(job=name):
                text = json.dumps(other)
                for maker in ("release-installer-assets.py assemble", "ck-aft-$target.zip", "module-aft.md"):
                    self.assertNotIn(maker, text)
                # The macOS app is signed together with its notices, so the jobs
                # that make it generate them. installer-assets checks the result.
                if name not in ("sign-macos", "rehearse-macos-app"):
                    self.assertNotIn(self.NOTICE_ACTION, text)

    def write_program(self, path: Path, stores: object) -> None:
        """A stand-in for the shipped program that answers only the flags the release asks."""
        formats = json.dumps({"formats_schema": 1, "stores": stores})
        path.write_text(
            "#!/bin/sh\ncase \"$1\" in\n"
            "  --version) echo 'aft 99.8.7-rc.1' ;;\n"
            f"  --formats) echo '{formats}' ;;\n"
            f'  --causes) cat "{self.root / "causes-aft.json"}" ;;\n'
            "  *) exit 2 ;;\nesac\n"
        )
        path.chmod(0o755)

    def test_notice_steps_use_shipped_targets_and_check_every_packaged_zip(self) -> None:
        steps = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]["installer-assets"]["steps"]
        indexes = {step.get("name"): i for i, step in enumerate(steps)}
        package = indexes["Package alpha distribution zips"]
        assemble = indexes["Assemble and verify installer release assets"]
        notices = [(i, s) for i, s in enumerate(steps) if s.get("uses", "").startswith(self.NOTICE_ACTION)]
        self.assertEqual(len(notices), 2 * len(self.TARGETS))
        targets = {
            "darwin-arm64": ("aarch64-apple-darwin", "build-macos.outputs.rust_version"),
            "darwin-x64": ("x86_64-apple-darwin", "build-macos.outputs.darwin_x64_rust_version"),
            "linux-arm64": ("aarch64-unknown-linux-gnu", "build-linux-arm64.outputs.rust_version"),
            "linux-x64": ("x86_64-unknown-linux-gnu", "build-linux-x64.outputs.rust_version"),
            "windows-arm64": ("aarch64-pc-windows-msvc", "build-win32-arm64.outputs.rust_version"),
            "windows-x64": ("x86_64-pc-windows-msvc", "build-win32-x64.outputs.rust_version"),
        }
        for label, (triple, toolchain) in targets.items():
            with self.subTest(target=triple):
                [(generate_index, generate), (check_index, check)] = [
                    (i, s) for i, s in notices if s["with"]["target"] == triple
                ]
                self.assertLess(generate_index, package)
                self.assertLess(package, check_index)
                self.assertLess(check_index, assemble)
                self.assertEqual(generate["with"]["output"], f"release-notices/{label}/{self.NOTICE}")
                self.assertEqual(check["with"]["mode"], "check")
                self.assertEqual(check["with"]["archive"], f"installer-assets/ck-aft-{label}.zip")
                self.assertEqual(generate["uses"], check["uses"])
                self.assertRegex(generate["uses"], "@[0-9a-f]{40}$")
                manifests = ["crates/aft/Cargo.toml"]
                feature = "wasm-grammars"
                if label.startswith("windows-"):
                    manifests.append("crates/aft-mxc-launch/Cargo.toml")
                    feature = f"agent-file-tools/{feature}"
                for step in (generate, check):
                    self.assertEqual(step["with"]["manifest-paths"].split(), manifests)
                    self.assertEqual(step["with"]["features"], feature)
                    self.assertEqual(step["with"]["program-name"], "ck-aft")
                    self.assertEqual(step["env"]["RUSTUP_TOOLCHAIN"], "${{ needs." + toolchain + " }}")

        pr_job = workflow_gates.parse_workflow(str(self.root / ".github/workflows/tests.yml"))["jobs"]["release-notices"]
        [pr_step] = [s for s in pr_job["steps"] if s.get("uses", "").startswith(self.NOTICE_ACTION)]
        linux = next(s for _, s in notices if s["with"]["target"] == "x86_64-unknown-linux-gnu")
        self.assertEqual(pr_step["uses"], linux["uses"])
        self.assertEqual(pr_job["runs-on"], "ubuntu-latest")
        self.assertEqual(pr_job["if"], "${{ github.event_name == 'pull_request' }}")
        for key in ("manifest-paths", "target", "features", "program-name"):
            self.assertEqual(pr_step["with"][key], linux["with"][key])

    def test_direct_downloads_ship_only_after_the_installer_checks_the_tested_bytes(self) -> None:
        jobs = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]
        build = jobs["installer-assets"]["steps"]
        publish = jobs["github-release"]["steps"]
        pack, save, fetch, check = (
            "Pack and verify direct downloads", "Save tested direct downloads",
            "Download tested direct downloads", "Verify direct downloads against tested programs",
        )
        steps = {step.get("name"): step for step in build + publish}
        for job, names in ((build, ["Prepare installer binaries", pack, save]),
                           (publish, ["Prepare release assets", fetch, check, "Generate checksums", "Create GitHub Release"])):
            positions = [job.index(steps[name]) for name in names]
            self.assertEqual(positions, sorted(positions))
        for name in (pack, save, fetch, check):
            self.assertNotIn("if", steps[name])
            self.assertNotIn("continue-on-error", steps[name])
        self.assertEqual(steps[save]["with"]["name"], "direct-downloads")
        self.assertEqual(steps[save]["with"]["path"], "direct-downloads/*.gz")
        self.assertEqual(steps[fetch]["with"], {
            "run-id": "${{ needs.tested-run.outputs.run_id }}", "github-token": "${{ github.token }}",
            "name": "direct-downloads", "path": "release-assets",
        })

        def run(name):
            command = steps[name]["run"].replace("scripts/direct-downloads.mjs", shlex.quote(str(self.root / "scripts/direct-downloads.mjs")))
            return subprocess.run(["bash", "-ec", command], cwd=self.workdir, capture_output=True, text=True)

        binaries = [f"aft-{os_name}-{arch}" for os_name in ("darwin", "linux") for arch in ("arm64", "x64")]
        binaries += [f"{name}-win32-{arch}.exe" for name in ("aft", "aft-mxc-launch") for arch in ("arm64", "x64")]
        for name in binaries:
            (self.output / name).write_bytes(name.encode())
        result = run(pack)
        self.assertEqual(result.returncode, 0, result.stderr)
        packed = self.workdir / "direct-downloads"
        self.assertEqual({p.name for p in packed.iterdir()}, {name + ".gz" for name in binaries})
        for name in binaries:
            archive = packed / (name + ".gz")
            self.assertEqual(gzip.decompress(archive.read_bytes()), name.encode())
            archive.rename(self.output / archive.name)
        for step in (check, "Generate checksums"):
            result = run(step)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(set((self.output / "checksums.sha256").read_text().splitlines()), {
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}" for path in self.output.glob("aft-*")
        })
        (self.output / "aft-win32-x64.exe.gz").write_bytes(gzip.compress(b"different program"))
        self.assertNotEqual(run(check).returncode, 0)
        with (self.output / "aft-win32-x64.exe").open("wb") as program:
            program.truncate(256 * 1024 * 1024 + 1)
        self.assertIn("268435457", run(check).stderr)

    @unittest.skipUnless(all(shutil.which(tool) for tool in ("zip", "shasum", "sha256sum")), "requires release host ZIP and checksum tools")
    def test_release_workflow_publishes_each_windows_launcher_and_checksum(self) -> None:
        jobs = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]
        scripts = {step.get("name"): step.get("run") for job in ("installer-assets", "github-release") for step in jobs[job]["steps"]}
        for target in self.TARGETS:
            notices = self.workdir / "release-notices" / target
            notices.mkdir(parents=True)
            (notices / self.NOTICE).write_text(f"{target} notices\n")
            if target.startswith("windows-"):
                platform = target.replace("windows-", "win32-")
                path = self.workdir / "artifacts" / platform
                path.mkdir(parents=True)
                (path / "aft.exe").write_bytes(f"{target} binary".encode())
                (path / "aft-mxc-launch.exe").write_bytes(f"{target} launcher".encode())
            elif target == "linux-arm64":
                path = self.workdir / "artifacts" / target
                path.mkdir(parents=True)
                (path / "aft").write_bytes(b"fixture binary")
            else:
                (self.output / f"aft-{target}").write_bytes(b"fixture binary")

        for step in ("Prepare installer binaries", "Package alpha distribution zips", "Prepare release assets", "Generate checksums"):
            result = subprocess.run(["bash", "-e", "-c", scripts[step]], cwd=self.workdir, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

        checksums = set((self.output / "checksums.sha256").read_text().splitlines())
        for target in self.TARGETS:
            with self.subTest(target=target), zipfile.ZipFile(self.stage / f"ck-aft-{target}.zip") as archive:
                names = ["ck-aft.exe", "aft-mxc-launch.exe"] if target.startswith("windows-") else ["ck-aft"]
                self.assertCountEqual(archive.namelist(), [*names, self.NOTICE])
                self.assertEqual(archive.read(self.NOTICE), f"{target} notices\n".encode())
        for arch in ("x64", "arm64"):
            target = f"windows-{arch}"
            with self.subTest(target=target), zipfile.ZipFile(self.stage / f"ck-aft-{target}.zip") as archive:
                self.assertEqual(archive.read("ck-aft.exe"), f"{target} binary".encode())
                launcher = f"{target} launcher".encode()
                self.assertEqual(archive.read("aft-mxc-launch.exe"), launcher)
                name = f"aft-mxc-launch-win32-{arch}.exe"
                self.assertEqual((self.output / name).read_bytes(), launcher)
                self.assertIn(f"{hashlib.sha256(launcher).hexdigest()}  {name}", checksums)

    def write_sidecar(self, path: Path) -> None:
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        path.with_suffix(".zip.sha256").write_text(f"{digest}  {path.name}\n")

    def stage_assets(self, *, linux_x64_payload: bytes = b"fixture binary bytes") -> Path:
        self.stage.mkdir(exist_ok=True)
        for target in self.TARGETS:
            path = self.stage / f"ck-aft-{target}.zip"
            member = zipfile.ZipInfo("ck-aft.exe" if target.startswith("windows-") else "ck-aft")
            member.external_attr = 0o100755 << 16
            with zipfile.ZipFile(path, "w") as archive:
                archive.writestr(self.NOTICE, f"{target} legal notices")
                archive.writestr(member, linux_x64_payload if target == "linux-x64" else b"fixture binary bytes")
                if target.startswith("windows-"):
                    archive.writestr("aft-mxc-launch.exe", b"fixture launcher bytes")
            self.write_sidecar(path)
        return self.stage / "ck-aft-darwin-x64.zip"

    def assert_assembly_refused(self, diagnostic: str) -> None:
        result = subprocess.run(
            [sys.executable, self.script, "assemble", self.stage, self.output, "--tag", self.TAG],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 1, result)
        self.assertIn(diagnostic, result.stderr)
        self.assertEqual(list(self.output.iterdir()), [])

    def test_assembly_rejects_missing_sidecar(self) -> None:
        path = self.stage_assets()
        path.with_suffix(".zip.sha256").unlink()
        self.assert_assembly_refused(f"wrong asset inventory: missing ['{path.name}.sha256']")

    def test_assembly_rejects_missing_zip(self) -> None:
        path = self.stage_assets()
        path.unlink()
        self.assert_assembly_refused(f"wrong asset inventory: missing ['{path.name}']")

    def test_assembly_rejects_extra_zip(self) -> None:
        path = self.stage_assets()
        extra = self.stage / "ck-aft-extra.zip"
        shutil.copyfile(path, extra)
        self.assert_assembly_refused(f"unexpected ['{extra.name}']")

    def test_assembly_rejects_digest_mismatch(self) -> None:
        path = self.stage_assets()
        path.with_suffix(".zip.sha256").write_text(f"{'0' * 64}  {path.name}\n")
        self.assert_assembly_refused("checksum does not match the ZIP")

    def test_assembly_rejects_extra_member_with_matching_digest(self) -> None:
        path = self.stage_assets()
        with zipfile.ZipFile(path, "a") as archive:
            archive.writestr("extra", b"unexpected bytes")
        self.write_sidecar(path)
        self.assert_assembly_refused(f"expected only nonempty files at the ZIP root: {self.NOTICE} and ck-aft")

    def test_assembly_rejects_zip_missing_notices_with_matching_digest(self) -> None:
        path = self.stage_assets()
        member = zipfile.ZipInfo("ck-aft")
        member.external_attr = 0o100755 << 16
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr(member, b"fixture binary bytes")
        self.write_sidecar(path)
        self.assert_assembly_refused(f"expected only nonempty files at the ZIP root: {self.NOTICE} and ck-aft")

    def test_assembly_rejects_windows_zip_missing_the_launcher_with_matching_digest(self) -> None:
        self.stage_assets()
        path = self.stage / "ck-aft-windows-x64.zip"
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr("ck-aft.exe", b"fixture binary bytes")
            archive.writestr(self.NOTICE, b"fixture legal notices")
        self.write_sidecar(path)
        self.assert_assembly_refused(f"expected only nonempty files at the ZIP root: {self.NOTICE} and aft-mxc-launch.exe and ck-aft.exe")

    def test_assembly_rejects_corrupt_zip_with_matching_digest(self) -> None:
        path = self.stage_assets()
        path.write_bytes(path.read_bytes().replace(b"fixture binary bytes", b"fixture corrupt byte"))
        self.write_sidecar(path)
        self.assert_assembly_refused("ZIP integrity check failed")

    def test_release_manifest_rejects_malformed_assets(self) -> None:
        path = self.workdir / "release-manifest.json"
        for raw, diagnostic in (
            ('{"requires_core":', "Expecting value"),
            ('["1.2.3"]', "manifest must be a JSON object"),
            ('{}', "requires_core must be a MAJOR.MINOR.PATCH string"),
            ('{"requires_core": 123}', "requires_core must be a MAJOR.MINOR.PATCH string"),
            ('{"requires_core": "1.2.3-rc.1"}', "requires_core must be a MAJOR.MINOR.PATCH string"),
            ('{"requires_core": "1.2.3", "version": "4.5.6"}', "unknown manifest keys: version"),
            ('{"requires_core": "1.2.3", "binaries": []}', "binaries must be a JSON object"),
            ('{"requires_core": "1.2.3", "binaries": {"ck-aft": {"reports": "aft 4.5.6", "version": "4.5.6"}}}',
             "binaries.ck-aft must contain only a reports key"),
            ('{"requires_core": "1.2.3", "binaries": {"ck-aft": {"reports": 456}}}',
             "binaries.ck-aft.reports must be a non-empty string"),
            *((f'{{"requires_core": "1.2.3", {field}}}', diagnostic) for field, diagnostic in (
                ('"stores": []', "stores must be a JSON object"),
                ('"stores": {"a.db": 0}', "stores.a.db must be an integer from 1 to 2147483647"),
                ('"stores": {"a.db": 2147483648}', "stores.a.db must be an integer from 1 to 2147483647"),
                ('"stores": {"a.db": true}', "stores.a.db must be an integer from 1 to 2147483647"),
                ('"stores": {"a.db": 1.0}', "stores.a.db must be an integer from 1 to 2147483647"),
                ('"stores": {"a.db": 1, "a.db": 2}', "duplicate JSON keys"),
                ('"stores": {"a.db": 1, "\\u0061.db": 1}', "duplicate JSON keys"),
                ('"stores": {"/a.db": 1}', "stores key '/a.db' must be a relative path"),
                ('"stores": {"../a.db": 1}', "stores key '../a.db' must be a relative path"),
                ('"stores": {"x//a.db": 1}', "stores key 'x//a.db' must be a relative path"),
                ('"stores": {"x/./a.db": 1}', "stores key 'x/./a.db' must be a relative path"),
                ('"stores": {"C:a.db": 1}', "stores key 'C:a.db' must be a relative path"),
                ('"stores": {"x\\\\a.db": 1}', "must be a relative path"),
                ('"formats": []', "formats must be a JSON object"),
                ('"formats": {"a": -1}', "formats.a must be an integer from 1 to 2147483647"),
                ('"formats": {"Undo": 1}', "formats name 'Undo' must be 1 to 64 of"),
                ('"formats": {"_undo": 1}', "formats name '_undo' must be 1 to 64 of"),
                ('"formats": {"": 1}', "formats name '' must be 1 to 64 of"),
                ('"formats": {"a": 1, "a": 1}', "duplicate JSON keys"),
                ('"stores": {"a.db": 1}, "formats": {"a.db": 1}', "names in both stores and formats: a.db"),
                ('"restore": {"how": "copy"}', "restore must be"),
            )),
        ):
            with self.subTest(manifest=raw):
                path.write_text(raw)
                result = subprocess.run(
                    [sys.executable, self.script, "check-manifest", path], capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 1, result)
                self.assertIn(diagnostic, result.stderr)

        path.write_text('{"requires_core": "1.2.3", "stores": {"db/a.db": 2147483647}, "formats": {"a.b_c-1": 1}, "restore": {"how": "nothing"}}')
        result = subprocess.run([sys.executable, self.script, "check-manifest", path], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result)


MAC_SIGNING_SECRETS = (
    "DEVELOPER_ID_APPLICATION_CERTIFICATE_BASE64", "DEVELOPER_ID_APPLICATION_CERTIFICATE_PASSWORD",
    "APP_STORE_CONNECT_API_KEY", "APP_STORE_CONNECT_API_KEY_ID", "APP_STORE_CONNECT_API_ISSUER_ID",
)


# These run only when the release's switch for the macOS app is on.
APP_SIGNING_STEPS = (
    "Install the shipped Rust version for the app's notices", "Generate the app's notices",
    "Take the signed program for the app", "Make, sign and notarize the app",
    "Check the app's finished ZIP", "Upload the signed app",
)


class ReleaseMacSigningWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(__file__).resolve().parents[2]
        self.jobs = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]
        self.job = self.jobs["sign-macos"]
        self.steps = {step.get("name", step.get("uses")): step for step in self.job["steps"]}

    def test_signing_runs_on_a_discarded_machine_with_only_pinned_actions(self) -> None:
        self.assertEqual(self.job["runs-on"], "macos-26")
        self.assertEqual(self.job["needs"], "build-macos")
        self.assertEqual(self.job["permissions"], {"contents": "read"})
        self.assertNotIn("continue-on-error", json.dumps(self.job))
        actions = [step["uses"] for step in self.job["steps"] if "uses" in step]
        app = "./.github/actions/macos-app"
        self.assertEqual([action.split("@")[0] for action in actions], [
            "actions/checkout", "actions/download-artifact", "cortexkit/commons/.github/actions/third-party-notices",
            app, "actions/upload-artifact", app, "actions/upload-artifact",
        ])
        wrapped = workflow_gates.parse_workflow(str(self.root / app / "action.yml"))["runs"]["steps"]
        for action in [*(action for action in actions if action != app), *(step["uses"] for step in wrapped)]:
            self.assertRegex(action, r"@[0-9a-f]{40}$")
        self.assertEqual(self.job["steps"][0]["with"], {"persist-credentials": "false"})
        built = {entry["arch"]: (entry["target"], entry["built"]) for entry in self.job["strategy"]["matrix"]["include"]}
        self.assertEqual(built, {
            arch: (target, f"${{{{ needs.build-macos.outputs.darwin_{arch}_hold_granted }}}}")
            for arch, target in (("arm64", "aarch64-apple-darwin"), ("x64", "x86_64-apple-darwin"))
        })
        for step in self.job["steps"]:
            cleanup = step.get("name") == "Remove signing credentials"
            app = " && env.AFT_MACOS_APP == 'true'" if step.get("name") in APP_SIGNING_STEPS else ""
            self.assertEqual(step["if"], ("always() && " if cleanup else "") + "matrix.built == 'true'" + app)

    def test_only_the_signing_job_sees_the_apple_secrets_and_it_removes_them_before_the_upload(self) -> None:
        names = list(self.steps)
        importing, signing = self.steps["Import signing credentials"], self.steps["Verify, sign and notarize"]
        self.assertEqual(importing["run"], "bash scripts/release-macos-credentials.sh import")
        self.assertEqual(importing["env"], {name: f"${{{{ secrets.{name} }}}}" for name in MAC_SIGNING_SECRETS})
        self.assertEqual(signing["env"], {
            "APP_STORE_CONNECT_API_KEY_PATH": "${{ runner.temp }}/notary-key.p8",
            **{name: f"${{{{ secrets.{name} }}}}" for name in MAC_SIGNING_SECRETS[3:]},
        })
        self.assertEqual(self.steps["Remove signing credentials"]["run"], "bash scripts/release-macos-credentials.sh remove")
        making = self.steps["Make, sign and notarize the app"]
        self.assertEqual({key: value for key, value in making["with"].items() if key.startswith("api-")}, {
            "api-key-path": "${{ runner.temp }}/notary-key.p8",
            "api-key-id": "${{ secrets.APP_STORE_CONNECT_API_KEY_ID }}",
            "api-issuer-id": "${{ secrets.APP_STORE_CONNECT_API_ISSUER_ID }}",
        })
        # The notices come from outside AFT, so they are generated before the certificate arrives.
        self.assertEqual(names[2:], [
            "Install the shipped Rust version for the app's notices", "Generate the app's notices",
            "Import signing credentials", "Verify, sign and notarize",
            "Take the signed program for the app", "Make, sign and notarize the app",
            "Remove signing credentials", "Upload the signed bundle",
            "Check the app's finished ZIP", "Upload the signed app",
        ])
        self.assertNotIn("env", self.job)
        for name, step in self.steps.items():
            if step not in (importing, signing, making):
                self.assertNotIn("secrets.", json.dumps(step), name)
        github = self.root / ".github"
        for path in sorted([*github.rglob("*.yml"), *github.rglob("*.yaml")]):
            text = path.read_text()
            if path.name == "release.yml":
                start = text.index("\n  sign-macos:\n")
                text = text[:start] + text[text.index("\n  e2e-darwin-arm64:\n", start):]
            for name in MAC_SIGNING_SECRETS:
                self.assertNotIn(name, text, path)

    def test_a_hanging_notarization_ends_after_30_minutes(self) -> None:
        script = (self.root / "scripts/release-sign-macos.sh").read_text()
        self.assertIn("--wait --timeout 30m", script)
        step = int(self.steps["Verify, sign and notarize"]["timeout-minutes"])
        self.assertTrue(30 < step <= 35, step)
        app = int(self.steps["Make, sign and notarize the app"]["timeout-minutes"])
        limit = int(self.job["timeout-minutes"])
        self.assertGreater(limit, step + app)
        # The keychain must not lock itself while the job can still sign.
        keychain = re.search(r"set-keychain-settings -lut (\d+) ", (self.root / "scripts/release-macos-credentials.sh").read_text())
        self.assertGreater(int(keychain[1]), limit * 60)

    def test_every_consumer_gets_the_signed_macos_bytes(self) -> None:
        sha = "${{ github.sha }}"
        self.assertEqual(self.steps["Download the build's bundle"]["with"]["name"], "shipped-darwin-${{ matrix.arch }}-" + sha)
        self.assertEqual(self.steps["Upload the signed bundle"]["with"]["name"], "signed-darwin-${{ matrix.arch }}-" + sha)
        self.assertEqual(self.steps["Upload the signed bundle"]["with"]["path"], "${{ runner.temp }}/signed/release.tar")
        self.assertEqual(self.steps["Upload the signed app"]["with"]["name"], "signed-app-darwin-${{ matrix.arch }}-" + sha)
        self.assertEqual(
            self.steps["Verify, sign and notarize"]["run"],
            'bash scripts/release-sign-macos.sh "${{ matrix.target }}" "$RUNNER_TEMP/shipped/release.tar" "$RUNNER_TEMP/signed/release.tar"',
        )
        consumers = {}
        for name, job in self.jobs.items():
            if name == "sign-macos":
                continue
            for step in job.get("steps", []):
                if step.get("uses", "").startswith("actions/download-artifact@"):
                    artifact = step["with"].get("name") or step["with"]["pattern"]
                    if "darwin" in artifact:
                        consumers.setdefault(name, set()).add(artifact)
        published = {f"tested-darwin-arm64-{sha}", f"signed-darwin-x64-{sha}"}
        # The app is the one form that a rehearsal also makes from unsigned bytes.
        # Nothing takes that app further.
        rehearsal = self.jobs["rehearse-macos-app"]
        self.assertEqual(rehearsal["strategy"], self.job["strategy"])
        self.assertEqual(consumers.pop("rehearse-macos-app"), {"shipped-darwin-${{ matrix.arch }}-" + sha})
        self.assertNotIn("upload-artifact", json.dumps(self.jobs["rehearse-macos-app"]))
        self.assertEqual([name for name, job in self.jobs.items() if "rehearse-macos-app" in job.get("needs", ())], [])
        self.assertEqual(consumers, {
            "e2e-darwin-arm64": {f"signed-darwin-arm64-{sha}", f"signed-app-darwin-arm64-{sha}"},
            "e2e-darwin-x64": {f"signed-darwin-x64-{sha}", f"signed-app-darwin-x64-{sha}"},
            "rehearse-publish": published,
            **{name: {artifact.replace(sha, "${{ needs.tested-run.outputs.commit }}") for artifact in published}
               for name in ("publish-npm", "github-release")},
            "installer-assets": published | {f"tested-app-darwin-{arch}-{sha}" for arch in ("arm64", "x64")},
        })
        for name in (*consumers, "publish-crates"):
            # The tested run holds signed files only if its signing job succeeded.
            source = "tested-run" if name.startswith("publish-") or name == "github-release" else "sign-macos"
            self.assertIn(source, self.jobs[name]["needs"], name)
        # The E2E job is the last macOS machine that can read a signature.
        checks = "\n".join(step.get("run", "") for step in self.jobs["e2e-darwin-arm64"]["steps"])
        self.assertIn("ck_aft_check_release_signature target/release/aft release-e2e", checks)


# Stand-ins for Apple's tools. codesign keeps its signature as a last line of
# JSON in the signed file, so signing changes the bytes as the real tool does.
# FAKE_* variables select one fault at a time.
MAC_TOOL_STAND_INS = r"""#!%(python)s
import json, os, pathlib, plistlib, sys, zipfile
tool, args = pathlib.Path(sys.argv[0]).name, sys.argv[1:]
env = os.environ
with open(env["FAKE_CALLS"], "a") as calls:
    calls.write(json.dumps([tool, *args]) + "\n")
MARK = b"\nFAKE-SIGNATURE:"

def signature(path):
    body, mark, data = pathlib.Path(path).read_bytes().rpartition(MARK)
    return (body, json.loads(data)) if mark else (data, None)

if tool == "codesign":
    path = args[-1]
    body, signed = signature(path)
    if "--sign" in args:
        value = lambda option: args[args.index(option) + 1]
        signed = {"identity": value("--sign"), "identifier": value("--identifier"),
                  "runtime": value("-o") == "runtime", "timestamp": "--timestamp" in args,
                  "entitlements": pathlib.Path(value("--entitlements")).read_text()}
        signed.update(json.loads(env.get("FAKE_SIGNATURE", "{}")))
        pathlib.Path(path).write_bytes(body + MARK + json.dumps(signed).encode())
    elif signed is None:
        sys.exit("code object is not signed at all")
    elif "--entitlements" in args:
        print(signed["entitlements"])
    elif "--verify" not in args:
        team = signed["identity"].rpartition("(")[2].rstrip(")") if "(" in signed["identity"] else "not set"
        flags = "0x10000(runtime)" if signed["runtime"] else "0x0(none)"
        lines = ["Identifier=" + signed["identifier"], "CodeDirectory v=20500 size=1 flags=" + flags + " hashes=1",
                 "TeamIdentifier=" + team]
        if "--verbose=2" in args:
            lines.append("Authority=" + signed["identity"])
            if signed["timestamp"]:
                lines.append("Timestamp=23 Dec 2026 at 09:00:00")
        print("\n".join(lines), file=sys.stderr)
elif tool == "security":
    if args[0] == env.get("FAKE_SECURITY_FAILS"):
        sys.exit("security: SecKeychainItemImport: MAC verification failed")
    if args[0] == "create-keychain":
        pathlib.Path(args[-1]).touch()
    elif args[0] == "import":
        assert pathlib.Path(args[1]).read_bytes() == b"fixture certificate"
    elif args[0] == "delete-keychain":
        pathlib.Path(args[-1]).unlink()
    elif args[0] == "find-identity":
        print(env["FAKE_IDENTITIES"])
elif tool == "xcrun" and args[0] == "dwarfdump":
    path = pathlib.Path(args[-1])
    if path.is_dir():
        print("UUID: %%s (arm64) %%s" %% ((path / "uuid").read_text(), path))
    else:
        print("UUID: 1111-22 (arm64) %%s" %% path)
elif tool == "xcrun" and args[:2] == ["notarytool", "submit"]:
    assert pathlib.Path(args[args.index("--key") + 1]).read_text() == "fixture notary key"
    with zipfile.ZipFile(args[2]) as submitted:
        assert submitted.namelist() == ["ck-aft"] and MARK in submitted.read("ck-aft")
    print(env.get("FAKE_NOTARY_REPLY", '{"id": "sub-1", "status": "Accepted", "message": "done"}'))
    sys.exit(int(env.get("FAKE_NOTARY_EXIT", "0")))
elif tool == "xcrun" and args[:2] == ["notarytool", "log"]:
    print('{"issues": [{"message": "fixture refusal reason for %%s"}]}' %% args[2])
elif tool == "ditto" and args[0] == "-x":
    with zipfile.ZipFile(args[2]) as archive:
        archive.extractall(args[3])
elif tool == "ditto":
    source = pathlib.Path(args[-2])
    with zipfile.ZipFile(args[-1], "w") as archive:
        archive.write(source, source.name)
elif tool == "PlistBuddy":
    plist = plistlib.loads(pathlib.Path(args[2]).read_bytes())
    command, _, key = args[1].partition(" :")
    if key:
        if key not in plist:
            sys.exit('Print: Entry, ":%%s", Does Not Exist' %% key)
        print(str(plist[key]).lower())
    else:
        print("Dict {\n" + "".join("    %%s = %%s\n" %% (k, str(v).lower()) for k, v in plist.items()) + "}")
else:
    sys.exit("unexpected call: %%s %%s" %% (tool, args))
"""


@unittest.skipIf(os.name == "nt", "the release's macOS tools are stood in for by shebang scripts")
class ReleaseMacSigningScriptTests(unittest.TestCase):
    TARGET = "aarch64-apple-darwin"
    IDENTITY = "Developer ID Application: Fixture Org (5R5846NBPW)"
    SECRETS = {
        "DEVELOPER_ID_APPLICATION_CERTIFICATE_BASE64": "Zml4dHVyZSBjZXJ0aWZpY2F0ZQ==",
        "DEVELOPER_ID_APPLICATION_CERTIFICATE_PASSWORD": "fixture-certificate-password",
        "APP_STORE_CONNECT_API_KEY": "fixture notary key",
        "APP_STORE_CONNECT_API_KEY_ID": "FIXTUREKEYID",
        "APP_STORE_CONNECT_API_ISSUER_ID": "fixture-issuer-id",
    }

    def setUp(self) -> None:
        self.root = Path(__file__).resolve().parents[2]
        self.native = runpy.run_path(str(self.root / "scripts/native-release-artifact.py"))
        scratch = self.root / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix="mac-signing-", dir=scratch)
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name)
        tools = self.temp / "bin"
        tools.mkdir()
        for name in ("codesign", "security", "xcrun", "ditto", "PlistBuddy"):
            (tools / name).write_text(MAC_TOOL_STAND_INS % {"python": sys.executable})
            (tools / name).chmod(0o755)
        self.calls_path = self.temp / "calls"
        self.runner = self.temp / "runner"
        self.runner.mkdir()
        self.keyfile = self.runner / "notary-key.p8"
        self.keyfile.write_text("fixture notary key")
        self.env = {
            **os.environ, "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}", "RUNNER_TEMP": str(self.runner),
            "TMPDIR": str(self.temp), "CK_AFT_PLIST_BUDDY": str(tools / "PlistBuddy"), "FAKE_CALLS": str(self.calls_path),
            "FAKE_IDENTITIES": f'  1) {"A" * 40} "{self.IDENTITY}"\n     1 valid identities found',
        }
        self.bundle = self.temp / "shipped/release.tar"
        self.signed = self.temp / "signed/release.tar"
        self.pack()

    def pack(self, **changes: object) -> None:
        """A bundle like the one a macOS build hands to the signing job."""
        stage = self.temp / "stage"
        shutil.rmtree(stage, ignore_errors=True)
        binary = stage / "target/release/aft"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"compiled program")
        dsym = stage / "native-release-dsym.zip"
        with zipfile.ZipFile(dsym, "w") as archive:
            archive.writestr("aft.dSYM/uuid", str(changes.pop("dsym_uuid", "1111-22")))
        self.manifest = {
            "schema": 1, "git_sha": self.native["output"]("git", "rev-parse", "HEAD"), "profile": "release",
            "target": self.TARGET, "rust_version": "1.99.0", "rust_verbose": "rustc 1.99.0", "package_version": "9.9.9",
            "profile_manifest_sha256": self.native["manifest_digest"](), "env": {}, "kind": "binary",
            "binary_sha256": self.native["digest"](binary), "dsym_sha256": self.native["digest"](dsym), **changes,
        }
        (stage / "native-release-manifest.json").write_text(json.dumps(self.manifest))
        self.bundle.parent.mkdir(exist_ok=True)
        with tarfile.open(self.bundle, "w") as archive:
            for path in ("native-release-manifest.json", "target/release/aft", "native-release-dsym.zip"):
                archive.add(stage / path, arcname=path)

    def calls(self) -> list[list[str]]:
        return [json.loads(line) for line in self.calls_path.read_text().splitlines()] if self.calls_path.exists() else []

    def sign(self, **env: str) -> subprocess.CompletedProcess:
        self.calls_path.unlink(missing_ok=True)
        return subprocess.run(
            ["bash", self.root / "scripts/release-sign-macos.sh", self.TARGET, self.bundle, self.signed],
            env={**self.env, "APP_STORE_CONNECT_API_KEY_PATH": str(self.keyfile), "APP_STORE_CONNECT_API_KEY_ID": "FIXTUREKEYID",
                 "APP_STORE_CONNECT_API_ISSUER_ID": "fixture-issuer-id", **env},
            capture_output=True, text=True,
        )

    def assert_refused(self, result: subprocess.CompletedProcess, reason: str) -> None:
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(reason, result.stdout + result.stderr)
        self.assertFalse(self.signed.exists(), "a refused program must not produce a signed bundle")
        self.assertEqual(list(self.runner.glob("aft-sign.*")), [])

    def test_signed_bundle_carries_the_developer_id_program_and_the_builds_provenance(self) -> None:
        result = self.sign()
        self.assertEqual(result.returncode, 0, result.stderr)
        signing = next(call for call in self.calls() if call[0] == "codesign" and "--sign" in call)
        self.assertEqual(signing[1:-1], [
            "--force", "--sign", self.IDENTITY, "--identifier", "ck-aft", "-o", "runtime",
            "--entitlements", str(self.root / "scripts/ck-aft.entitlements.plist"), "--timestamp",
        ])
        submit = next(call for call in self.calls() if call[1:3] == ["notarytool", "submit"])
        for option in (["--wait"], ["--timeout", "30m"]):
            self.assertIn(option[0], submit)
            self.assertEqual(submit[submit.index(option[0]):][:len(option)], option)
        with tarfile.open(self.signed) as archive:
            manifest = json.load(archive.extractfile("native-release-manifest.json"))
            program = archive.extractfile("target/release/aft").read()
            mode = archive.getmember("target/release/aft").mode
        self.assertTrue(program.startswith(b"compiled program\nFAKE-SIGNATURE:"))
        self.assertEqual(mode & 0o777, 0o755)
        self.assertEqual(manifest, {
            **self.manifest, "binary_sha256": hashlib.sha256(program).hexdigest(),
            "build_binary_sha256": self.manifest["binary_sha256"],
        })
        self.assertIn("dSYM matches the signed program: 1111-22 (arm64)", result.stdout)
        self.assertEqual(list(self.runner.glob("aft-sign.*")), [])

    def test_a_bundle_of_another_commit_target_or_content_is_never_signed(self) -> None:
        for change, reason in (({"git_sha": "f" * 40}, "mismatch: git_sha"), ({"target": "x86_64-apple-darwin"}, "mismatch: target"),
                               ({"binary_sha256": "0" * 64}, "binary checksum mismatch"),
                               ({"dsym_sha256": "0" * 64}, "dSYM checksum mismatch")):
            with self.subTest(change=change):
                self.pack(**change)
                self.assert_refused(self.sign(), reason)
                self.assertEqual(self.calls(), [])

    def test_only_one_developer_id_identity_of_our_team_can_sign(self) -> None:
        line = '  1) ' + "A" * 40 + ' "{}"'
        reason = "exactly one valid Developer ID Application identity of team 5R5846NBPW"
        for identities in ("     0 valid identities found", line.format("Apple Development: Fixture Org (5R5846NBPW)"),
                           line.format("Developer ID Application: Another Org (AAAAAAAAAA)"),
                           line.format(self.IDENTITY) + "\n" + line.format("Developer ID Application: Second Name (5R5846NBPW)")):
            with self.subTest(identities=identities):
                self.assert_refused(self.sign(FAKE_IDENTITIES=identities), reason)
                self.assertNotIn("codesign", [call[0] for call in self.calls()])

    def test_the_signature_is_read_back_before_apple_sees_the_program(self) -> None:
        for fault, reason in (
            ({"identifier": "aft"}, "signature identifier is not ck-aft"),
            ({"identity": "-"}, "signed ad hoc (no TeamIdentifier)"),
            ({"identity": "Developer ID Application: Another Org (AAAAAAAAAA)"}, "signed by team AAAAAAAAAA, expected 5R5846NBPW"),
            ({"identity": "Apple Development: Fixture Org (5R5846NBPW)"}, "not signed with a Developer ID Application certificate"),
            ({"timestamp": False}, "signature has no secure timestamp"),
            ({"runtime": False}, "hardened runtime missing"),
            ({"entitlements": '<plist version="1.0"><dict/></plist>'}, "library validation not disabled"),
        ):
            with self.subTest(fault=fault):
                self.assert_refused(self.sign(FAKE_SIGNATURE=json.dumps(fault)), reason)
                self.assertNotIn("notarytool", [call[1] for call in self.calls()])

    def test_a_dsym_of_another_build_is_refused(self) -> None:
        self.pack(dsym_uuid="3333-44")
        self.assert_refused(self.sign(), "the dSYM doesn't match the signed program")

    def test_a_refused_or_unfinished_notarization_fails_and_prints_apples_log(self) -> None:
        for status, code in (("Invalid", "0"), ("Rejected", "1"), ("In Progress", "0"), ("Accepted", "1")):
            with self.subTest(status=status, code=code):
                result = self.sign(FAKE_NOTARY_REPLY=json.dumps({"id": "sub-7", "status": status}), FAKE_NOTARY_EXIT=code)
                self.assert_refused(result, f"status {status}, notarytool exit {code}")
                self.assertIn("fixture refusal reason for sub-7", result.stdout)
        # Without a submission there is no log to fetch.
        self.assert_refused(self.sign(FAKE_NOTARY_REPLY="", FAKE_NOTARY_EXIT="69"), "status unknown, notarytool exit 69")
        self.assertNotIn(["notarytool", "log"], [call[1:3] for call in self.calls()])

    def credentials(self, phase: str, **env: str) -> subprocess.CompletedProcess:
        return subprocess.run(["bash", self.root / "scripts/release-macos-credentials.sh", phase],
                              env={**self.env, **env}, capture_output=True, text=True)

    def test_missing_secrets_fail_with_a_clear_sentence_and_leave_nothing(self) -> None:
        self.keyfile.unlink()
        for name in self.SECRETS:
            with self.subTest(secret=name):
                # GitHub passes a secret that doesn't exist as an empty string.
                result = self.credentials("import", **{**self.SECRETS, name: ""})
                self.assertEqual(result.returncode, 1, result)
                self.assertIn(f"::error::macOS release bytes can't be signed: this repository has no secret {name}.", result.stderr)
                self.assertEqual(self.calls(), [])
                self.assertEqual(list(self.runner.iterdir()), [])

    def test_credentials_stay_out_of_the_log_and_are_all_removed_even_after_a_failed_import(self) -> None:
        self.keyfile.unlink()
        for fault in ("", "import"):
            with self.subTest(fault=fault):
                imported = self.credentials("import", FAKE_SECURITY_FAILS=fault, **self.SECRETS)
                self.assertEqual(imported.returncode == 0, not fault, imported.stderr)
                self.assertEqual(self.keyfile.read_text(), self.SECRETS["APP_STORE_CONNECT_API_KEY"])
                for path in self.runner.iterdir():
                    if path.suffix in (".p8", ".p12"):
                        self.assertEqual(path.stat().st_mode & 0o077, 0, path)
                if not fault:
                    self.assertEqual({path.name for path in self.runner.iterdir()}, {"notary-key.p8", "developer-id.keychain-db"})
                removed = self.credentials("remove")
                self.assertEqual(removed.returncode, 0, removed.stderr)
                self.assertEqual(list(self.runner.iterdir()), [])
                log = imported.stdout + imported.stderr + removed.stdout + removed.stderr
                for value in (*self.SECRETS.values(), "fixture certificate"):
                    self.assertNotIn(value, log)
        self.assertEqual(self.credentials("remove").returncode, 0, "removing twice must not fail the job")


class ReleaseBuildPathTests(unittest.TestCase):
    """Shipped programs must not name the build machine's folders."""

    FLAG = "--remap-path-prefix="
    BUILDS = {
        "build-linux-arm64": "aarch64-unknown-linux-gnu", "build-linux-x64": "x86_64-unknown-linux-gnu",
        "build-win32-arm64": "aarch64-pc-windows-msvc", "build-win32-x64": "x86_64-pc-windows-msvc",
        "release-darwin-arm64": "aarch64-apple-darwin", "release-darwin-x64": "x86_64-apple-darwin",
    }

    def setUp(self) -> None:
        self.root = Path(__file__).resolve().parents[2]
        self.script = self.root / "scripts/release-build-paths.py"
        self.jobs = workflow_gates.parse_workflow(str(self.root / ".github/workflows/release.yml"))["jobs"]

    def test_every_release_build_sets_the_names_before_compiling_and_checks_what_it_ships(self) -> None:
        for name, target in self.BUILDS.items():
            with self.subTest(build=name):
                if name.startswith("release-"):
                    steps = workflow_gates.parse_workflow(str(self.root / f".github/actions/{name}/action.yml"))["runs"]["steps"]
                else:
                    steps = self.jobs[name]["steps"]
                runs = [step.get("run", "") for step in steps]
                builds = [i for i, run in enumerate(runs) if re.search(r"\b(?:cargo|cross) (?:build|rustc)\b", run)]
                self.assertTrue(builds)
                variable = f"CARGO_TARGET_{target.upper().replace('-', '_')}_RUSTFLAGS"
                if "linux" in target:
                    env = self.jobs[name]["env"]
                    self.assertEqual(env[variable], "--remap-path-prefix=/project=/aft --remap-path-prefix=/target=/aft/out")
                else:
                    configure = next(i for i, run in enumerate(runs) if run.endswith(f"release-build-paths.py configure --target {target}"))
                    self.assertLess(configure, builds[0])
                check = next(i for i, run in enumerate(runs) if "release-build-paths.py check " in run)
                self.assertGreater(check, builds[-1])
                self.assertNotIn("if", steps[check])
                programs = ["target/release/aft"] if name == "release-darwin-arm64" else [f"target/{target}/release/aft"]
                if "windows" in target:
                    programs = [f"target/{target}/release/aft.exe", f"target/{target}/release/aft-mxc-launch.exe"]
                else:
                    changed = [i for i, run in enumerate(runs) if run.startswith("strip ") or "release-debug-symbols.py" in run]
                    self.assertGreater(check, max(changed))
                self.assertEqual(runs[check].split(" check ")[1].split(" --also ")[0].split(), programs)
                shipped = [i for i, step in enumerate(steps) if "pack-binary" in step.get("run", "")
                           or step.get("with", {}).get("name") in ("linux-arm64", "win32-arm64")]
                self.assertLess(check, min(shipped))

    def test_only_release_builds_change_the_compiler_flags(self) -> None:
        # Other flags would make every stored third-party crate useless.
        for path in [*(self.root / ".github").rglob("*.y*ml"), self.root / ".cargo/config.toml", self.root / "Cargo.toml"]:
            relative = path.relative_to(self.root).as_posix()
            if relative == ".github/workflows/release.yml" or "/release-darwin-" in relative:
                continue
            text = path.read_text()
            self.assertNotIn("release-build-paths", text, relative)
            self.assertNotIn("remap-path-prefix", text, relative)

    def run_script(self, home: Path, *args: str, **env: str) -> subprocess.CompletedProcess:
        rustc = home / "bin/rustc"
        rustc.parent.mkdir(parents=True, exist_ok=True)
        rustc.write_text(f'#!/bin/sh\n[ "$*" = "--print sysroot" ] && echo "{home}/.rustup/toolchains/stable"\n')
        rustc.chmod(0o755)
        clean = {name: value for name, value in os.environ.items() if name not in ("CARGO_HOME", "AFT_CI_TARGET_DIR", "RUNNER_TEMP")}
        return subprocess.run(
            [sys.executable, self.script, *args], capture_output=True, text=True,
            env={**clean, "HOME": str(home), "PATH": f"{home}/bin{os.pathsep}{os.environ['PATH']}", **env},
        )

    @unittest.skipIf(os.name == "nt", "uses a shebang stand-in for rustc")
    def test_specific_folders_get_their_own_neutral_name(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            github_env = home / "github-env"
            result = self.run_script(home, "configure", "--target", "aarch64-apple-darwin", GITHUB_ENV=str(github_env))
            self.assertEqual(result.returncode, 0, result.stderr)
            name, _, value = github_env.read_text().strip().partition("=")
            self.assertEqual(name, "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS")
            # rustc uses the last match, so the home folder must come first.
            self.assertEqual(value.split(), [
                f"{self.FLAG}{home}=/build", f"{self.FLAG}{self.root}=/aft",
                f"{self.FLAG}{home}/.cargo=/cargo", f"{self.FLAG}{home}/.rustup/toolchains/stable=/rust",
            ])
            spaced = home / "with space"
            spaced.mkdir()
            result = self.run_script(spaced, "configure", "--target", "aarch64-apple-darwin", GITHUB_ENV=str(github_env))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("no folder may contain one", result.stderr)

    @unittest.skipIf(os.name == "nt", "uses a shebang stand-in for rustc")
    def test_a_program_that_names_a_build_folder_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            clean, leaking = home / "clean", home / "leaking"
            clean.write_bytes(b"\x00/cargo/registry/src/x/lib.rs\x00/rust/lib/rustlib/src\x00/aft/out/gen.rs\x00")
            also = ("--also", "/target/x86_64-unknown-linux-gnu")
            result = self.run_script(home, "check", str(clean), *also)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("no trace of", result.stdout)
            for folder in (f"{home}/.cargo/registry/src/x/lib.rs", f"{home}/.rustup/toolchains/stable/lib",
                           f"{self.root}/crates/aft/src/main.rs", "/target/x86_64-unknown-linux-gnu/release/build/gen.rs"):
                with self.subTest(folder=folder):
                    # No separator before the path: Rust stores strings back to back.
                    leaking.write_bytes(clean.read_bytes() + b"message" + folder.encode() + b"\x00")
                    result = self.run_script(home, "check", str(clean), str(leaking), *also)
                    self.assertEqual(result.returncode, 1, result.stdout)
                    self.assertIn(f"{leaking} names the build machine's folder", result.stderr)
                    self.assertIn(folder, result.stderr)


class CacheSaveRefGateTests(unittest.TestCase):
    """A main-only cache write is policy; a main-only check or job is dead code."""

    def _scan(self, steps_yaml: str) -> list[str]:
        import tempfile

        text = (
            "on:\n  push:\n    branches: [main, 'train/**']\n"
            "concurrency:\n  group: x-${{ github.ref }}\n"
            "jobs:\n  unit:\n    runs-on: ubuntu-latest\n    steps:\n" + steps_yaml
        )
        with tempfile.NamedTemporaryFile("w", suffix=".yml", delete=False) as handle:
            handle.write(text)
        refs, _warns, _group = workflow_gates.scan(handle.name)
        return refs

    def test_main_only_cache_save_is_not_a_dead_ref_gate(self) -> None:
        refs = self._scan(
            "      - name: Save cache on main\n"
            "        if: ${{ github.ref == 'refs/heads/main' }}\n"
            "        uses: actions/cache/save@v4\n"
            "        with: {path: x, key: y}\n"
        )
        self.assertEqual(refs, [])

    def test_main_only_ordinary_step_is_still_refused(self) -> None:
        refs = self._scan(
            "      - name: Check only on main\n"
            "        if: ${{ github.ref == 'refs/heads/main' }}\n"
            "        run: ./check.sh\n"
        )
        self.assertEqual(len(refs), 1, refs)

    def test_main_only_cache_restore_is_still_refused(self) -> None:
        refs = self._scan(
            "      - name: Restore only on main\n"
            "        if: ${{ github.ref == 'refs/heads/main' }}\n"
            "        uses: actions/cache/restore@v4\n"
            "        with: {path: x, key: y}\n"
        )
        self.assertEqual(len(refs), 1, refs)


    def test_main_only_job_that_fills_the_cache_is_not_a_dead_ref_gate(self) -> None:
        save = "      - uses: actions/cache/save@v4\n        with: {path: x, key: y}\n"
        check = "      - run: ./check.sh\n"
        main_push = "  push:\n    branches: [main]\n"
        for triggers, steps, refused in (
            (main_push, save, 0),
            (main_push + "  workflow_dispatch:\n", check + save, 0),
            (main_push, check, 1),
            (main_push + "  pull_request:\n", save, 1),
            (main_push + "  workflow_call:\n", save, 1),
            ("  push:\n    branches: [main, 'train/**']\n", save, 1),
            ("  push:\n", save, 1),
        ):
            with self.subTest(triggers=triggers, steps=steps):
                text = (
                    f"on:\n{triggers}"
                    "concurrency:\n  group: x-${{ github.ref }}\n"
                    "jobs:\n  save:\n    if: ${{ github.ref == 'refs/heads/main' }}\n"
                    f"    runs-on: ubuntu-latest\n    steps:\n{steps}"
                )
                with tempfile.NamedTemporaryFile("w", suffix=".yml", delete=False) as handle:
                    handle.write(text)
                refs, _warns, _group = workflow_gates.scan(handle.name)
                self.assertEqual(len(refs), refused, refs)


class NightlySoakTests(unittest.TestCase):
    def test_runs_three_parallel_calls_on_the_default_branch_at_0200_utc(self) -> None:
        root = Path(__file__).resolve().parents[2] / ".github/workflows"
        soak = workflow_gates.parse_workflow(str(root / "nightly-soak.yml"))
        tests = workflow_gates.parse_workflow(str(root / "tests.yml"))
        self.assertEqual(set(soak["on"]), {"schedule", "workflow_dispatch"})
        self.assertEqual(soak["on"]["schedule"], [{"cron": "0 2 * * *"}])
        self.assertEqual(set(soak["jobs"]), {"soak-1", "soak-2", "soak-3"})
        for lane, job in soak["jobs"].items():
            with self.subTest(lane=lane):
                self.assertEqual(job["uses"], "./.github/workflows/tests.yml")
                self.assertEqual(job["if"], "${{ github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/heads/train/') }}")
                self.assertNotIn("needs", job)
                self.assertNotIn("concurrency", job)
                self.assertEqual(job["with"], {"soak_lane": lane, "cache_write": "false"})
        inputs = tests["on"]["workflow_call"]["inputs"]
        self.assertEqual(inputs["soak_lane"]["type"], "string")
        self.assertEqual(inputs["soak_lane"]["default"], "")
        # A run ID alone would still be identical across the three calls.
        self.assertTrue(tests["concurrency"]["group"].endswith(
            "${{ inputs.soak_lane && format('-{0}-{1}', github.run_id, inputs.soak_lane) || '' }}",
        ))

    def test_passes_lane_and_cache_policy_to_every_nested_suite(self) -> None:
        root = Path(__file__).resolve().parents[2] / ".github/workflows"
        tests = workflow_gates.parse_workflow(str(root / "tests.yml"))
        for workflow_name in ("tests.yml", "_unit-suite.yml", "_e2e-suite.yml"):
            with self.subTest(workflow=workflow_name):
                workflow = workflow_gates.parse_workflow(str(root / workflow_name))
                self.assertEqual(workflow["env"]["AFT_CI_ARTIFACT_PREFIX"],
                                 "${{ inputs.soak_lane && format('{0}-', inputs.soak_lane) || '' }}")
                if workflow_name != "tests.yml":
                    self.assertEqual(workflow["env"]["AFT_CI_CACHE_READ_ONLY"], "${{ !inputs.cache_write }}")
                cache_write = workflow["on"]["workflow_call"]["inputs"]["cache_write"]
                self.assertEqual(cache_write["type"], "boolean")
                self.assertEqual(cache_write["default"], "true")
        for suite in ("unit", "unit-windows-arm64", "e2e"):
            with self.subTest(suite=suite):
                params = tests["jobs"][suite]["with"]
                self.assertEqual(params["soak_lane"], "${{ inputs.soak_lane || '' }}")
                self.assertEqual(params["cache_write"], "${{ toJSON(inputs.cache_write) != 'false' }}")
        gate = tests["jobs"]["search-quality-gate"]["steps"]
        download = next(step for step in gate if step.get("id") == "download-release-aft")
        self.assertEqual(download["with"]["name"], ARTIFACT_PREFIX + "search-quality-aft-${{ github.sha }}")


class BranchPatternTests(unittest.TestCase):
    def test_single_star_does_not_match_slash(self) -> None:
        self.assertTrue(workflow_gates.branch_patterns_include("train/fix", ["train/*"]))
        self.assertFalse(workflow_gates.branch_patterns_include("train/feature/fix", ["train/*"]))

    def test_double_star_matches_nested_branches(self) -> None:
        self.assertTrue(workflow_gates.branch_patterns_include("train/feature/fix", ["train/**"]))

    def test_question_mark_matches_exactly_one_non_slash_character(self) -> None:
        self.assertTrue(workflow_gates.branch_patterns_include("train/a", ["train/?"]))
        self.assertFalse(workflow_gates.branch_patterns_include("train/ab", ["train/?"]))
        self.assertFalse(workflow_gates.branch_patterns_include("train/a/b", ["train/?"]))

    def test_character_class_and_range(self) -> None:
        self.assertTrue(workflow_gates.branch_patterns_include("release/7", ["release/[0-9]"]))
        self.assertFalse(workflow_gates.branch_patterns_include("release/a", ["release/[0-9]"]))

    def test_leading_negation_excludes_then_later_positive_reincludes(self) -> None:
        patterns = ["train/**", "!train/private/**"]
        self.assertFalse(workflow_gates.branch_patterns_include("train/private/secret", patterns))
        self.assertTrue(workflow_gates.branch_patterns_include(
            "train/private/approved", [*patterns, "train/private/approved"],
        ))


class LightPREventGateTests(unittest.TestCase):
    def test_native_schema_gate_reuses_the_wasm_debug_build(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        steps = suite["jobs"]["unit-linux"]["steps"]
        build = next(
            step for step in steps if step.get("run") == "cargo build --features wasm-grammars -p agent-file-tools"
        )
        gate = next(step for step in steps if step.get("name") == "Native generated-schema byte gate")
        self.assertLess(steps.index(build), steps.index(gate))
        self.assertEqual(gate["run"], "bun packages/opencode-plugin/scripts/build-tool-schemas.ts --check")
        self.assertEqual(gate["env"]["AFT_HASHLINE_SCHEMA_GENERATOR"],
                         "${{ github.workspace }}/target/debug/hashline-schema-artifact")

    def test_worker_payload_probe_label_names_the_explicit_stdio_contract(self) -> None:
        root = Path(__file__).resolve().parents[2]
        source = (root / "crates/aft/tests/sandbox_launch_probe.rs").read_text()
        self.assertTrue("fn task_store_paths_are_denied_while_explicit_stdin_remains_readable()" in source,
                        "the payload probe must name its explicit-stdin contract")
        self.assertFalse("fn task_store_paths_are_denied_while_held_payload_fd_remains_readable()" in source,
                         "the old high-FD inheritance label must not overstate this probe")

    def test_worker_read_landlock_is_required_and_emitted_for_every_main_event(self) -> None:
        root = Path(__file__).resolve().parents[2]
        required = (root / ".github/required-checks.txt").read_text().splitlines()
        self.assertIn("Unit / Worker GitHub reads (required Landlock)", required)
        workflow = workflow_gates.parse_workflow(str(root / ".github/workflows/tests.yml"))
        for event in ("pull_request", "push"):
            config = workflow["on"][event]
            self.assertIn("main", config["branches"])
            self.assertNotIn("paths", config)
            self.assertNotIn("paths-ignore", config)
        self.assertEqual(workflow["jobs"]["unit"]["if"], "${{ !cancelled() }}")
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        job = suite["jobs"]["worker-gh-read-landlock"]
        self.assertEqual(job["name"], "Worker GitHub reads (required Landlock)")
        # Like every other unit leaf job it skips pull requests and runs in the
        # merge queue and on main, so every commit that lands has passed it.
        self.assertEqual(workflow_gates.landing_condition(job["if"]), "${{ !inputs.windows_arm64_only && github.event_name != 'pull_request' }}")
        self.assertEqual(str(job["env"]["AFT_REQUIRE_LANDLOCK"]), "1")

    def test_required_landlock_jobs_stay_on_ubuntu_24_04(self) -> None:
        root = Path(__file__).resolve().parents[2]
        jobs = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))["jobs"]
        for job_id in ("worker-gh-read-landlock", "sandbox-landlock-probes"):
            with self.subTest(job=job_id):
                self.assertEqual(jobs[job_id]["runs-on"], "ubuntu-24.04")

    def test_pr_exclusion_is_an_event_warning_not_a_dead_train_ref_gate(self) -> None:
        self.assertEqual(workflow_gates.classify("${{ github.event_name != 'pull_request' }}"), "warn")

    def test_a_main_only_job_counts_unless_it_can_never_turn_the_run_red(self) -> None:
        template = """name: Tests
on:
  push:
    branches: [main, "train/**"]
jobs:
  look:
    if: ${{ github.ref == 'refs/heads/main' }}
    runs-on: ubuntu-latest
%s    steps:
      - run: "true"
"""
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "tests.yml"
            for line, found in (("", 1), ("    continue-on-error: false\n", 1), ("    continue-on-error: true\n", 0)):
                with self.subTest(line=line):
                    path.write_text(template % line, encoding="utf-8")
                    self.assertEqual(len(workflow_gates.scan(str(path))[0]), found)

    def test_pr_exclusion_does_not_hide_a_main_only_ref_gate(self) -> None:
        self.assertEqual(workflow_gates.classify(
            "${{ github.event_name != 'pull_request' && github.ref == 'refs/heads/main' }}",
        ), "ref")

    def test_tests_workflow_reports_every_context_used_by_the_release_gate(self) -> None:
        root = Path(__file__).resolve().parents[2]
        workflow = workflow_gates.parse_workflow(str(root / ".github/workflows/tests.yml"))
        task_scopes = workflow["jobs"]["unit-linux-task-scopes"]
        required = {
            context for line in (root / ".github/required-checks.txt").read_text().splitlines()
            if (context := line.partition("#")[0].strip())
        }
        self.assertIn(task_scopes["name"], required)
        self.assertEqual(len(required), 31)
        jobs = {job.get("name", job_id): job for job_id, job in workflow["jobs"].items()}
        for job_id in ("unit", "e2e"):
            caller = workflow["jobs"][job_id]
            suite = workflow_gates.parse_workflow(str(root / caller["uses"]))
            for job in suite["jobs"].values():
                name = f"{caller['name']} / {job['name']}"
                self.assertNotIn(name, jobs)
                jobs[name] = job
        for context in required:
            with self.subTest(context=context):
                self.assertIn(context, jobs)
                self.assertNotIn("strategy", jobs[context])
                if " / " in context or context == task_scopes["name"]:
                    self.assertIn(workflow_gates.landing_condition(jobs[context]["if"]), (
                        "${{ github.event_name != 'pull_request' }}",
                        "${{ github.event_name != 'pull_request' || inputs.pr_platform_advisory }}",
                        "${{ always() && github.event_name != 'pull_request' }}",
                        "${{ !inputs.windows_arm64_only && github.event_name != 'pull_request' }}",
                        "${{ !inputs.windows_arm64_only && (github.event_name != 'pull_request' || inputs.pr_platform_advisory) }}",
                        "${{ always() && !inputs.windows_arm64_only && github.event_name != 'pull_request' }}",
                    ))

    def test_static_integration_shards_share_one_partition_action(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        wrappers = []
        for job in suite["jobs"].values():
            steps = job.get("steps", [])
            for step in steps:
                if step.get("uses") == "./.github/actions/integration-shard":
                    wrappers.append((job, step))
        self.assertEqual(len(wrappers), 9)
        expected = {(os, str(shard)) for os in ("linux", "macos", "windows") for shard in (1, 2, 3)}
        actual = {(step["with"]["platform"], step["with"]["shard"]) for _, step in wrappers}
        self.assertEqual(actual, expected)
        for job, step in wrappers:
            platform, shard = step["with"]["platform"], step["with"]["shard"]
            label, runner, timeout = {
                "linux": ("Linux", "ubuntu-22.04", "45"),
                "macos": ("macOS", "macos-26", "70"),
                "windows": ("Windows", WINDOWS_UNIT_RUNNER, "30"),
            }[platform]
            with self.subTest(platform=platform, shard=shard):
                self.assertEqual(job["name"], f"Cargo integration shard {shard}/3 ({label})")
                self.assertEqual(job["runs-on"], runner)
                self.assertEqual(job["timeout-minutes"], timeout)
                self.assertEqual(job["needs"], f"unit-{platform}-nextest-archive")
                self.assertNotIn("strategy", job)
                if platform == "linux":
                    self.assertEqual(job["steps"], [{"uses": "actions/checkout@v5"}, step])
                else:
                    steps = job["steps"]
                    self.assertEqual(steps[0], {"uses": "actions/checkout@v5"})
                    work = steps[1:]
                    self.assertEqual(work[0]["uses"], "actions/setup-python@v6")
                    self.assertEqual(work[1], WINDOWS_UNIT_NATIVE_STATE_SETUP if platform == "windows" else NATIVE_STATE_SETUP)
                    self.assertEqual(work[2]["uses"], "./.github/actions/setup-bun")
                    self.assertEqual(work[3]["uses"], "actions/setup-node@v5")
                    setup = [{"uses": WINDOWS_PAGEFILE_ACTION}] if platform == "windows" else []
                    # Hosted macOS shards save filtered system logs when they fail.
                    diagnostics = [{
                        "uses": "./.github/actions/macos-failure-diagnostics",
                        "if": "${{ failure() && runner.environment == 'github-hosted' && steps.integration-shard.outcome == 'failure' }}",
                        "timeout-minutes": "5",
                        "with": {
                            "gate-log": f"${{{{ runner.temp }}}}/macos-integration-shard-{shard}.log",
                            "artifact-name": f"macos-integration-shard-{shard}-kernel-log",
                        },
                    }] if platform == "macos" else []
                    self.assertEqual(work[4:], [*setup, step, *diagnostics])
        action = workflow_gates.parse_workflow(str(root / ".github/actions/integration-shard/action.yml"))
        self.assertEqual(action["runs"]["using"], "composite")
        steps = action["runs"]["steps"]
        gate_steps = [step for step in steps if "./scripts/rust-test-gate.sh" in step.get("run", "")]
        self.assertEqual(len(gate_steps), 2)
        self.assertEqual({step["if"] for step in gate_steps}, {"inputs.platform == 'windows'", "inputs.platform != 'windows'"})
        for step in gate_steps:
            self.assertEqual(step["shell"], "bash")
            self.assertEqual(step["env"]["AFT_NEXTEST_PARTITION"], "time:${{ inputs.shard }}/3")
            self.assertEqual(step["env"]["AFT_GATE_PHASES"], "nextest")
            self.assertEqual(step["env"]["AFT_GATE_SKIP_RELEASE_STORM"], "1")
        download = next(step for step in steps if step.get("uses") == "./.github/actions/download-artifact-retry")
        self.assertEqual(download["with"]["name"],
                         "${{ inputs.platform == 'windows' && runner.arch == 'ARM64' && 'windows-arm64' || inputs.platform }}-nextest-archive")

    def test_windows_integration_installs_rust_src_before_nextest(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/integration-shard/action.yml"))
        steps = action["runs"]["steps"]
        windows = "inputs.platform == 'windows'"
        toolchain = next(step for step in steps if step.get("uses") == "./.github/actions/windows-unit-rust")
        nextest = next(step for step in steps if step.get("if") == windows and
                       "./scripts/rust-test-gate.sh" in step.get("run", ""))
        installs = [step for step in steps if "rustup component add rust-src" in step.get("run", "")]
        self.assertEqual(len(installs), 1)
        install = installs[0]
        self.assertEqual(install["if"], windows + " && runner.environment == 'github-hosted'")
        self.assertLess(steps.index(toolchain), steps.index(install))
        self.assertLess(steps.index(install), steps.index(nextest))
        self.assertIn("/lib/rustlib/src/rust/library/Cargo.lock", install["run"])


class GrammarIntelWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/grammar-loader.yml"
        self.jobs = workflow_gates.parse_workflow(str(path))["jobs"]

    def test_intel_check_is_independent_of_the_matrix_and_fails_on_a_bad_build(self) -> None:
        native, build, intel = (self.jobs[job] for job in ("loader", "build-loader-intel", "loader-intel"))
        self.assertNotIn("macos-26-intel", str(native["strategy"]["matrix"]))
        self.assertNotIn("needs", native)
        self.assertEqual(build["runs-on"], "macos-26")
        self.assertEqual(build["if"], "github.event_name != 'pull_request'")
        self.assertEqual(intel["runs-on"], "macos-26-intel")
        self.assertEqual(intel["name"], "loader (macos-26-intel)")
        self.assertEqual(intel["needs"], "build-loader-intel")
        self.assertEqual(intel["if"], "${{ !cancelled() && github.event_name != 'pull_request' }}")
        guard = intel["steps"][0]
        self.assertNotIn("if", guard)
        self.assertNotIn("continue-on-error", guard)
        self.assertEqual(guard["env"]["BUILD_RESULT"], "${{ needs.build-loader-intel.result }}")
        for result in ("success", "failure", "cancelled", "skipped"):
            with self.subTest(result=result):
                check = subprocess.run(["bash", "-e", "-c", guard["run"]], capture_output=True,
                                       env={**os.environ, "BUILD_RESULT": result})
                self.assertEqual(check.returncode, 0 if result == "success" else 1, check.stderr)

    def test_intel_downloader_and_loader_matrix_share_the_actual_checks(self) -> None:
        native = {s.get("name"): s for s in self.jobs["loader"]["steps"]}
        build = self.jobs["build-loader-intel"]["steps"]
        intel = self.jobs["loader-intel"]["steps"]
        upload = next(s for s in build if s.get("uses") == "actions/upload-artifact@v4")
        download = next(s for s in intel if s.get("uses") == "actions/download-artifact@v4")
        self.assertEqual(upload["with"]["name"], download["with"]["name"])
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        unpack = next(s for s in intel if s.get("name") == "Unpack Intel grammar tests")
        self.assertLess(intel.index(download), intel.index(unpack))
        self.assertIn("AFT_GRAMMAR_ARTIFACT_DIR=", unpack["run"])
        names = [
            "Loader state and compile tests",
            "HLSL outline and zoom with the published grammar",
            "Process restart and concurrent publication",
            "SystemVerilog outline and zoom with the published grammar",
            "Verify offline SystemVerilog reading and missing-grammar errors",
            "Luau extraction tests",
            "Hardened Pulley smoke without executable-memory entitlements",
            "Fixed Pulley engine and no native cache",
        ]
        self.assertEqual([s["name"] for s in intel[intel.index(unpack) + 1:]], names)
        for step in intel[intel.index(unpack) + 1:]:
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)
            self.assertEqual(step["run"], native[step["name"]]["run"])

    @unittest.skipIf(os.name == "nt", "uses executable shell stand-ins for the archived programs")
    def test_archived_integration_uses_package_fixtures_and_its_own_aft(self) -> None:
        root = Path(__file__).resolve().parents[2]
        scratch = root / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            artifact = Path(directory)
            group = artifact / "systemverilog"
            group.mkdir()
            child, harness = group / "aft", group / "integration"
            child.write_text("#!/bin/sh\necho 'archived AFT child'\n")
            harness.write_text(
                "#!/bin/sh\nset -eu\n"
                'test "$PWD" = "$CARGO_MANIFEST_DIR"\n'
                'test -f "tests/fixtures/systemverilog/top.sv"\n'
                'test "$*" = "systemverilog_outline_test --include-ignored"\n'
                'exec "$AFT_TEST_AFT_BINARY"\n'
            )
            for path in (child, harness):
                path.chmod(0o755)
            manifest = artifact / "manifest.json"
            data = {"workspace": str(root), "tests": {"systemverilog": [
                {"package": "crates/aft", "binary": "integration"},
            ]}}
            command = [sys.executable, str(root / "scripts/grammar-ci.py"), "test", "systemverilog",
                       "systemverilog_outline_test", "--include-ignored"]
            env = {**os.environ, "AFT_GRAMMAR_ARTIFACT_DIR": directory, "PATH": directory}
            manifest.write_text(json.dumps(data))
            good = subprocess.run(command, env=env, capture_output=True, text=True, check=True)
            self.assertEqual(good.stdout, "archived AFT child\n")
            data["workspace"] = str(artifact)
            manifest.write_text(json.dumps(data))
            wrong = subprocess.run(command, env=env, capture_output=True, text=True)
            self.assertEqual(wrong.returncode, 1, wrong)
            self.assertEqual(wrong.stdout, "")
            self.assertIn("grammar tests were built in", wrong.stderr)


class CISpeedWorkflowTests(unittest.TestCase):
    def test_cross_checks_cmake_in_its_build_image_and_dev_rebuild_enables_grammars(self) -> None:
        root = Path(__file__).resolve().parents[2]
        workflow = workflow_gates.parse_workflow(str(root / ".github/workflows/release.yml"))
        for arch, target in (("arm64", "AARCH64"), ("x64", "X86_64")):
            job = workflow["jobs"][f"build-linux-{arch}"]
            build = next(step for step in job["steps"] if step.get("run", "").startswith("cross build"))
            self.assertEqual(build["env"][f"CROSS_TARGET_{target}_UNKNOWN_LINUX_GNU_PRE_BUILD"], "scripts/check-cmake.sh")
            self.assertEqual(build["env"]["CROSS_BUILD_OPTS"], "--no-cache")
            effective_env = workflow["env"] | build["env"]
            self.assertIn("CARGO_INCREMENTAL", effective_env["CROSS_BUILD_ENV_PASSTHROUGH"].split())
            self.assertFalse(any(step.get("name") == "Check CMake for wasm-grammars" for step in job["steps"]))
        self.assertIn("cargo build --release -p agent-file-tools --features wasm-grammars", (root / "scripts/dev-rebuild.sh").read_text())

    def test_default_build_guard_executes_refusals_with_cmake_unavailable(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/grammar-loader.yml"
        workflow = workflow_gates.parse_workflow(str(path))
        job = workflow["jobs"]["default-build"]
        command = next(step["run"] for step in job["steps"] if "Default build" in step.get("name", ""))
        self.assertIn("exit 127", command)
        self.assertLess(command.index('export PATH="$absent:$PATH"'), command.index("cargo check"))
        self.assertIn("--lib -- grammar_disabled_", command)
        self.assertIn("grammar_unavailable_survives_the_content_record_boundary --exact", command)
        self.assertIn('test ! -e "$AFT_NO_CMAKE_MARKER"', command)
        self.assertNotIn("--features wasm-grammars", command)

    def test_search_quality_gate_scores_the_binary_its_own_run_built(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/tests.yml"
        workflow = workflow_gates.parse_workflow(str(path))
        producer = workflow["jobs"]["search-quality-binary"]
        self.assertFalse(any(step.get("uses", "").startswith("actions/cache") for step in producer["steps"]))
        build = next(step for step in producer["steps"] if step.get("name") == "Build shared search-quality AFT")
        self.assertNotIn("if", build)
        self.assertEqual(build["run"], "cargo build --features wasm-grammars --profile ci-storm --locked -p agent-file-tools --bin aft")
        # The gate must read the same profile's binary it downloads, and its
        # fallback build must produce it, or the benchmark would score a
        # binary of a different build than the producer measured.
        gate = workflow["jobs"]["search-quality-gate"]
        download = next(step for step in gate["steps"] if step.get("id") == "download-release-aft")
        self.assertEqual(download["with"]["path"], "target/ci-storm")
        fallback = next(step for step in gate["steps"] if step.get("name") == "Build the product binary when the artifact is absent")
        self.assertEqual(fallback["run"], build["run"])
        evaluate = next(step for step in gate["steps"] if step.get("name") == "Evaluate committed search-quality reference")
        self.assertEqual(evaluate["env"]["AFT_BINARY_PATH"], "${{ github.workspace }}/target/ci-storm/aft")

    def test_direct_ci_storm_nextest_run_keeps_all_failures(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = workflow_gates.parse_workflow(str(root / ".github/actions/storm-suite/action.yml"))
        commands = "\n".join(step.get("run", "") for step in action["runs"]["steps"])
        self.assertIn("cargo nextest run --no-fail-fast", commands)
        self.assertIn("./.github/actions/storm-suite", workflow_job("unit-linux-storm"))

    def test_nextest_install_requires_cache_retry_and_published_checksum(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action_path = root / ".github/actions/setup-nextest/action.yml"
        action = workflow_gates.parse_workflow(str(action_path))
        self.assertEqual(action["inputs"]["version"]["default"], "0.9.138")
        steps = action["runs"]["steps"]

        cache = next(step for step in steps if step.get("id") == "nextest-cache")
        self.assertEqual(cache["uses"], "actions/cache@v4")
        self.assertEqual(cache["with"]["path"], "~/.cargo/bin/cargo-nextest*")
        self.assertIn("cargo-nextest-${{ inputs.version }}-${{ runner.os }}", cache["with"]["key"])
        self.assertIn("${{ runner.arch }}", cache["with"]["key"])

        restore = next(step for step in steps if step.get("id") == "nextest-read-only-cache")
        self.assertEqual(restore["uses"], "actions/cache/restore@v4")
        self.assertEqual(restore["with"], cache["with"])
        hosted = "runner.environment == 'github-hosted'"
        self.assertEqual(cache["if"], f"{hosted} && env.AFT_CI_CACHE_READ_ONLY != 'true'")
        self.assertEqual(restore["if"], f"{hosted} && env.AFT_CI_CACHE_READ_ONLY == 'true'")

        install = next(step for step in steps if step.get("name") == "Download and install cargo-nextest")
        self.assertEqual(install["if"],
                         "steps.nextest-cache.outputs.cache-hit != 'true' && steps.nextest-read-only-cache.outputs.cache-hit != 'true'")
        script = install["run"]
        self.assertIn("--retry-all-errors", script)
        self.assertIn("--retry-max-time 180", script)
        self.assertIn('--output "$archive"', script)
        self.assertIn('test -s "$archive"', script)
        self.assertIn("sha256sum --check --status", script)
        self.assertIn("shasum -a 256 --check --status", script)
        for digest in (
            "3793bf0c27607b196f502c39b2108f571de89fcda7586ae6beefa11ee177b216",
            "124baa34d160355fa8a8bed053856270cfcf132659e76a0bc8bbcdfc093266b7",
            "e4606198dd067299f16863dcf5b9be007b9cae041e468c417884fc224760c0f4",
            "e4d5595674916267278a0ac821b221c977faa4416f122f004fae41ae1ac2f2ac",
        ):
            self.assertIn(digest, script)

    def test_nextest_tar_uses_relative_archive_paths_for_runner_temp(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = workflow_gates.parse_workflow(str(root / ".github/actions/setup-nextest/action.yml"))
        install = next(step for step in action["runs"]["steps"] if step.get("name") == "Download and install cargo-nextest")
        script = install["run"]
        tar_calls = [
            line.strip()
            for line in script.splitlines()
            if re.search(r"\btar\s+-(?:t|x)zf\b", line)
        ]
        self.assertEqual(len(tar_calls), 2)
        self.assertIn('cd "$RUNNER_TEMP"', script)
        self.assertLess(script.index('cd "$RUNNER_TEMP"'), script.index("tar -tzf"))
        for call in tar_calls:
            self.assertIn('"$archive_name"', call)
            self.assertNotIn("$RUNNER_TEMP", call)
            self.assertNotIn('"$archive"', call)

    @unittest.skipIf(os.name == "nt", "uses POSIX executables for curl and tar stubs")
    def test_nextest_release_asset_checks_the_archive_before_extraction(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = workflow_gates.parse_workflow(str(root / ".github/actions/setup-nextest/action.yml"))
        install = next(step for step in action["runs"]["steps"] if step.get("name") == "Download and install cargo-nextest")
        release = "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.138"
        cases = (
            (
                "macOS", ["https://get.nexte.st/0.9.138/mac", f"{release}/cargo-nextest-0.9.138-universal-apple-darwin.tar.gz"],
                "124baa34d160355fa8a8bed053856270cfcf132659e76a0bc8bbcdfc093266b7",
            ),
            (
                "Windows", [f"{release}/cargo-nextest-0.9.138-aarch64-pc-windows-msvc.tar.gz"],
                "e4d5595674916267278a0ac821b221c977faa4416f122f004fae41ae1ac2f2ac",
            ),
        )
        for (runner_os, urls, pin), valid in ((case, valid) for case in cases for valid in (True, False)):
            with self.subTest(os=runner_os, valid=valid), tempfile.TemporaryDirectory() as tmp:
                fixture = Path(tmp)
                curl = fixture / "curl"
                curl.write_text(textwrap.dedent("""\
                    #!/bin/bash
                    for arg in "$@"; do
                      if [[ "$output_next" == 1 ]]; then output="$arg"; output_next=0; fi
                      if [[ "$arg" == --output ]]; then output_next=1; fi
                    done
                    url="${!#}"
                    printf '%s\\n' "$url" >> "$DOWNLOADS"
                    case "$url" in
                      https://get.nexte.st/*) exit 6 ;;
                      *) printf '%s\\n' "$PAYLOAD" > "$output" ;;
                    esac
                    """))
                curl.chmod(0o755)
                tar = fixture / "tar"
                tar.write_text('#!/bin/bash\nprintf "%s\\n" "$1" >> "$EXTRACTIONS"\necho cargo-nextest\n')
                tar.chmod(0o755)
                downloads, tar_calls = fixture / "downloads", fixture / "tar-calls"
                env = dict(os.environ, PATH=f"{fixture}:{os.environ['PATH']}", HOME=tmp, RUNNER_TEMP=tmp,
                           RUNNER_ENVIRONMENT="github-hosted", NEXTEST_VERSION="0.9.138",
                           NEXTEST_RUNNER_OS=runner_os, NEXTEST_RUNNER_ARCH="ARM64",
                           DOWNLOADS=str(downloads), EXTRACTIONS=str(tar_calls),
                           PAYLOAD="fixture archive" if valid else "corrupt archive")
                # Keep the actual checksum command but give it a small, known payload.
                script = install["run"].replace(pin, hashlib.sha256(b"fixture archive\n").hexdigest())
                result = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True, timeout=15)
                self.assertEqual(downloads.read_text().splitlines(), urls, result.stderr)
                if valid:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(tar_calls.read_text().splitlines(), ["-tzf", "-xzf"])
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(tar_calls.exists(), "a mismatched fallback may not reach tar")

    def test_tool_downloads_are_never_piped_to_tar(self) -> None:
        root = Path(__file__).resolve().parents[2] / ".github"
        violations = []
        paths = (
            *root.glob("workflows/*.yml"),
            *root.glob("workflows/*.yaml"),
            *root.glob("actions/**/*.yml"),
            *root.glob("actions/**/*.yaml"),
        )
        for path in paths:
            text = path.read_text().replace("\\\n", " ")
            if re.search(r"(?im)\b(?:curl|wget)\b[^\n]*\|\s*tar\b", text):
                violations.append(str(path.relative_to(root.parent)))
        self.assertEqual(violations, [], "download archives to a file before validating and extracting them")

    def test_nextest_has_one_shared_installer_for_every_workflow_site(self) -> None:
        root = Path(__file__).resolve().parents[2]
        github = root / ".github"
        download_sites = [
            path.relative_to(root).as_posix()
            for path in github.rglob("*.yml")
            if re.search(r"get\.nexte\.st/|github\.com/nextest-rs/nextest/releases/download/", path.read_text())
        ]
        self.assertEqual(download_sites, [".github/actions/setup-nextest/action.yml"])

        unit = workflow_gates.parse_workflow(str(github / "workflows/_unit-suite.yml"))
        uses = [
            step.get("uses")
            for job in unit["jobs"].values()
            for step in job.get("steps", [])
        ]
        self.assertEqual(uses.count("./.github/actions/setup-nextest"), 23)
        shard = workflow_gates.parse_workflow(str(github / "actions/integration-shard/action.yml"))
        self.assertEqual(
            sum(step.get("uses") == "./.github/actions/setup-nextest" for step in shard["runs"]["steps"]),
            1,
        )

    def test_pyright_npm_install_retries_transient_registry_errors(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = workflow_gates.parse_workflow(str(root / ".github/actions/integration-shard/action.yml"))
        install = next(step for step in action["runs"]["steps"] if step.get("name") == "Install Pyright integration dependency")
        command = install["run"]
        self.assertIn("pyright@1.1.411", command)
        self.assertIn("--fetch-retries=5", command)
        self.assertIn("--fetch-retry-mintimeout=10000", command)
        self.assertIn("--fetch-retry-maxtimeout=60000", command)

    def test_library_does_not_embed_binary_build_revision(self) -> None:
        root = Path(__file__).resolve().parents[2] / "crates/aft"
        emitted = {"AFT_BUILD_GIT_SHA"}
        self.assertIn('option_env!("AFT_BUILD_GIT_SHA")', (root / "src/main.rs").read_text())
        build_script = (root / "build.rs").read_text()
        for name in emitted:
            self.assertNotIn(
                name, build_script, "Windows resources must not depend on the commit revision"
            )
        violations = []
        for source in (root / "src").rglob("*.rs"):
            if source == root / "src/main.rs":
                continue
            for name in emitted:
                if re.search(rf'(?:option_env|env)\s*!\s*\(\s*"{re.escape(name)}"', source.read_text()):
                    violations.append(f"{source.relative_to(root)}: {name}")
        self.assertEqual(violations, [], "per-commit build data belongs in the binary, not the library")

    def test_stage_card_supplies_the_binary_build_revision(self) -> None:
        root = Path(__file__).resolve().parents[2]
        stage_card = (root / "scripts/stage-card.sh").read_text()
        export = 'export AFT_BUILD_GIT_SHA="$(git rev-parse HEAD)"'
        build = "cargo build --features wasm-grammars --release -p agent-file-tools --bin aft"
        self.assertIn(export, stage_card)
        self.assertLess(stage_card.index(export), stage_card.index(build))

    def test_test_builds_keep_symbolication_without_full_debug_types(self) -> None:
        workflow = workflow_gates.parse_workflow(str(
            Path(__file__).resolve().parents[2] / ".github/workflows/_unit-suite.yml",
        ))
        self.assertEqual(workflow["env"].get("CARGO_PROFILE_TEST_DEBUG"), "line-tables-only")
        self.assertEqual(workflow["env"].get("CARGO_PROFILE_DEV_DEBUG"), "line-tables-only")
        self.assertNotIn("CARGO_PROFILE_RELEASE_DEBUG", workflow["env"])
        self.assertNotIn("CARGO_PROFILE_STAGE_DEBUG", workflow["env"])

    def test_measurement_pushes_run_the_full_tests_workflow(self) -> None:
        path = Path(__file__).resolve().parents[2] / ".github/workflows/tests.yml"
        workflow = workflow_gates.parse_workflow(str(path))
        for branch in ("main", "train/nested/fix", "ci-speed/deps-cache", "ci-speed/workspace"):
            with self.subTest(branch=branch):
                self.assertTrue(workflow_gates.push_matches(workflow, branch))
        self.assertNotIn("paths", workflow_gates.on_section(workflow)["push"])


class RustPRAdvisoryWorkflowTests(unittest.TestCase):
    def test_advisory_platform_shards_reuse_the_suite_and_are_never_required(self) -> None:
        root = Path(__file__).resolve().parents[2]
        advisory = workflow_gates.parse_workflow(str(root / ".github/workflows/rust-pr-advisory.yml"))
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        required = (root / ".github/required-checks.txt").read_text().splitlines()

        pull_request = advisory["on"]["pull_request"]
        self.assertEqual(pull_request["branches"], ["main"])
        self.assertEqual(set(pull_request["paths"]), {
            "crates/**", "Cargo.toml", "Cargo.lock", "rust-toolchain*",
            ".github/workflows/_unit-suite.yml",
        })
        self.assertEqual(advisory["concurrency"]["group"], "rust-pr-advisory-${{ github.event.pull_request.number }}")
        self.assertEqual(str(advisory["concurrency"]["cancel-in-progress"]).lower(), "true")

        caller = advisory["jobs"]["platform-rust-tests"]
        self.assertEqual(caller["name"], "Rust PR advisory")
        self.assertEqual(caller["uses"], "./.github/workflows/_unit-suite.yml")
        self.assertEqual(str(caller["with"]["pr_platform_advisory"]).lower(), "true")
        self.assertNotIn("if", caller)
        self.assertFalse(any(caller["name"] in name for name in required))
        arm64 = advisory["jobs"]["windows-arm64-rust-tests"]
        self.assertEqual(set(advisory["jobs"]), {"platform-rust-tests", "windows-arm64-rust-tests"})
        self.assertEqual(arm64["uses"], caller["uses"])
        self.assertEqual(arm64["with"], {"pr_platform_advisory": "true", "windows_arm64_only": "true"})
        self.assertNotIn("if", arm64)
        self.assertFalse(any(name.startswith(f"{arm64['name']} / ") for name in required))
        suite_input = suite["on"]["workflow_call"]["inputs"]["pr_platform_advisory"]
        self.assertEqual(str(suite_input["required"]).lower(), "false")
        self.assertEqual(str(suite_input["default"]).lower(), "false")

        platform_jobs = (
            "unit-macos-nextest-archive", "unit-macos-libtest-archive", "unit-macos-bin-archive",
            "unit-macos-nextest", "unit-macos-nextest-2", "unit-macos-nextest-3",
            "unit-macos-libtest-shard", "unit-windows-nextest-archive", "unit-windows-libtest-shard",
            "unit-macos-native-checks", "unit-windows-native-inputs", "unit-windows-inventory-proof",
            "unit-windows-cargo", "unit-windows-cargo-2", "unit-windows-cargo-3",
        )
        for job_id in platform_jobs:
            with self.subTest(job=job_id):
                events = "github.event_name != 'pull_request' || inputs.pr_platform_advisory"
                if job_id.startswith("unit-macos-"):
                    events = f"{SKIP_ON_ARM64}({events})"
                self.assertEqual(
                    workflow_gates.landing_condition(suite["jobs"][job_id]["if"]),
                    f"${{{{ {events} }}}}",
                )
        self.assertEqual(
            workflow_gates.landing_condition(suite["jobs"]["unit-macos-watcher"]["if"]),
            "${{ !inputs.windows_arm64_only && github.event_name != 'pull_request' }}",
        )
        self.assertEqual(
            workflow_gates.landing_condition(suite["jobs"]["unit-windows-watcher"]["if"]),
            "${{ github.event_name != 'pull_request' }}",
        )


class LinuxUnitWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(__file__).resolve().parents[2]
        self.jobs = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))["jobs"]

    def test_fetched_daemon_jobs_read_wire_version_from_the_shared_pin(self) -> None:
        root = Path(__file__).resolve().parents[2]
        consumers = 0
        for name in ("_unit-suite.yml", "beta-pin-gate.yml"):
            workflow = workflow_gates.parse_workflow(str(root / ".github/workflows" / name))
            for job in workflow["jobs"].values():
                steps = job.get("steps", [])
                fetches = [step for step in steps if step.get("id") == "subc_core"]
                if not fetches:
                    continue
                self.assertEqual(len(fetches), 1)
                self.assertIn("./scripts/fetch-subc-core.sh --print-wire-version", fetches[0]["run"])
                for step in steps:
                    env = step.get("env", {})
                    if env.get("SUBC_CORE_BIN") == "${{ steps.subc_core.outputs.path }}":
                        self.assertEqual(env.get("SUBC_CORE_WIRE_VERSION"), "${{ steps.subc_core.outputs.wire_version }}")
                        consumers += 1
        self.assertEqual(consumers, 4)

    def test_real_daemon_job_runs_ignored_tool_provider_tests_on_landing_events(self) -> None:
        job = self.jobs["unit-linux-real-daemon"]
        self.assertEqual(job["name"], "Real-daemon tool-provider tests (Linux)")
        self.assertEqual(workflow_gates.landing_condition(job["if"]), "${{ !inputs.windows_arm64_only && github.event_name != 'pull_request' }}")
        self.assertEqual(job["runs-on"], "ubuntu-24.04")
        # The script stops hung tests after 10 minutes (checked below). The rest
        # of the job's limit is for the build, which can take 14.
        self.assertLessEqual(int(job["timeout-minutes"]), 30)
        self.assertNotIn("needs", job)
        self.assertNotIn("continue-on-error", job)
        self.assertIn({"uses": "./.github/actions/setup-nextest"}, job["steps"])
        run = next(step for step in job["steps"] if step.get("run") == "bash scripts/ci-real-daemon-tests.sh")
        pinned = next(step for step in job["steps"] if step.get("id") == "pinned_daemon")
        self.assertIn("./scripts/fetch-subc-core.sh", pinned["run"])
        self.assertLess(job["steps"].index(pinned), job["steps"].index(run))
        self.assertEqual(run["env"]["AFT_TEST_SUBC_CORE_BINARY"], "${{ steps.pinned_daemon.outputs.path }}")
        upload = next(step for step in job["steps"] if step.get("name") == "Upload real-daemon diagnostics on failure")
        self.assertEqual(upload["if"], "failure()")
        self.assertEqual(upload["uses"], "./.github/actions/upload-artifact-retry")
        self.assertEqual(upload["with"]["path"], "${{ runner.temp }}/aft-real-daemon-diagnostics/")
        self.assertLessEqual(int(upload["with"]["retention-days"]), 3)
        root = Path(__file__).resolve().parents[2]
        script = (root / "scripts/ci-real-daemon-tests.sh").read_text()
        for required in (
            "--features wasm-grammars -p agent-file-tools --test rest --features "
            '"test-hooks,test-scope-owner,test-settings-protection,test-timing-hooks"',
            'cargo nextest run "${selection[@]}" --no-run', 'timeout 10m cargo nextest run "${selection[@]}"',
            "--no-tests fail --run-ignored only",
            "--no-fail-fast", "--failure-output final", "--status-level pass", "--final-status-level fail",
            "-E 'test(/^tool_provider_subc_e2e::/)'",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=",
            "scripts/ci-real-daemon-test-runner.sh", "while sleep 60", 'tail -n 60 "$log"',
            'mktemp -d "$base/aft-real-daemon.XXXXXXXX"', 'export TMPDIR="$run_root/tmp"',
            "stat -L -c '%a %u:%g %n'", "Insecure daemon fixture ancestor:", "trap cleanup EXIT",
        ):
            with self.subTest(required=required):
                self.assertIn(required, script)

    def test_real_daemon_runner_isolates_each_test_process_and_cleans_up(self) -> None:
        root = Path(__file__).resolve().parents[2]
        runner = root / "scripts/ci-real-daemon-test-runner.sh"
        keys = ("HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                "XDG_STATE_HOME", "XDG_CACHE_HOME", "TMPDIR")
        with tempfile.TemporaryDirectory() as directory:
            homes = []
            for rc in (0, 7):
                probe = "\n".join(f'printf \'%s\\n\' "${key}"' for key in keys)
                probe += '\ntest "$(umask)" = "0077" || exit 99'
                probe += f'\nmkdir -p "$TMPDIR/daemon-fixture/runtime"\nexit {rc}'
                result = subprocess.run(
                    ["bash", str(runner), "bash", "-c", probe],
                    capture_output=True, text=True,
                    env={**os.environ, "AFT_REAL_DAEMON_RUN_ROOT": directory},
                )
                self.assertEqual(result.returncode, rc, result.stderr)
                paths = [Path(line) for line in result.stdout.splitlines()]
                self.assertEqual(len(paths), len(keys))
                self.assertEqual(len(set(paths)), len(keys))
                fixture = paths[0].parent
                self.assertEqual(fixture.parent, Path(directory))
                self.assertTrue(all(path.parent == fixture for path in paths))
                self.assertFalse(fixture.exists(), "runner must clean up even after a failure")
                homes.append(paths[0])
            self.assertNotEqual(*homes)

    @unittest.skipUnless(sys.platform == "linux", "daemon runner uses GNU stat")
    def test_real_daemon_gate_exports_only_safe_case_diagnostics_on_failure(self) -> None:
        root = Path(__file__).resolve().parents[2]
        runner = root / "scripts/ci-real-daemon-test-runner.sh"
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            case = base / "fake-case"
            case.write_text(textwrap.dedent('''\
                #!/usr/bin/env bash
                set -euo pipefail
                mkdir -p "$TMPDIR/.tmpfake/logs" "$TMPDIR/.tmpfake/runtime"
                printf 'cookie-unseen\n' > "$TMPDIR/.tmpfake/runtime/subc-connection.json"
                {
                  printf '%s image_deploy_start\n' "$(date +%s%3N)"
                  printf '%s daemon_connection_published\n' "$(date +%s%3N)"
                  printf '%s daemon_route_accepted_aft\n' "$(date +%s%3N)"
                } >> "$AFT_REAL_DAEMON_CASE_DIR/timeline"
                printf '%s INFO control.rs:10 module=aft code=- reason=- route.open accepted\n' "$(date +%s%3N)" > "$AFT_REAL_DAEMON_CASE_DIR/daemon.log"
                printf 'unrecognized daemon message cookie-unseen\n' >> "$AFT_REAL_DAEMON_CASE_DIR/daemon.log"
                stamp="$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)"
                {
                  printf '%s [aft-startup] pid=42 phase=nonce_capture_start elapsed_ms=0\n' "$stamp"
                  printf '%s [aft] INFO subc attach: authenticated to daemon via cookie-unseen\n' "$stamp"
                  printf '%s INFO  aft: subc attach authenticated to the daemon path=cookie-unseen\n' "$stamp"
                  printf '%s INFO  aft: readiness: flipped ready after 10 ms (cookie-unseen)\n' "$stamp"
                  for ((i=0; i<3000; i++)); do printf '%s oversized module message cookie-unseen\n' "$stamp"; done
                  printf '%s WARN  aft: cookie-unseen\n' "$stamp"
                } > "$TMPDIR/.tmpfake/logs/aft.stderr.log"
                printf "thread 'case' (42) panicked at crates/aft/tests/tool_provider_subc_e2e.rs:1:2:\\nmodule_warming live=false cookie-unseen\\n" >&2
                printf "thread 'cookie-unseen' (42) panicked at /cookie-unseen/crates/aft/tests/rest/../tool_provider_subc_e2e/hosted_meaning.rs:83:9:\\ncookie-unseen\\n" >&2
                printf "thread 'case' (42) panicked at crates/aft/tests/tool_provider_subc_e2e/cookie-unseen.rs:1:2:\\ncookie-unseen\\n" >&2
                exit "$FIXTURE_EXIT"
                '''))
            cargo = base / "cargo"
            cargo.write_text(textwrap.dedent(f'''\
                #!/usr/bin/env bash
                if [[ $2 == --version ]]; then echo 'cargo-nextest fixture'; exit 0; fi
                for argument; do if [[ $argument == --no-run ]]; then echo 'built'; exit 0; fi; done
                exec bash {shlex.quote(str(runner))} bash {shlex.quote(str(case))} tool_provider_subc_e2e::fixture_case
                '''))
            cargo.chmod(0o755)
            env = {**os.environ, "PATH": str(base) + os.pathsep + os.environ["PATH"], "RUNNER_TEMP": directory}
            export = base / "aft-real-daemon-diagnostics"
            for code in (0, 7):
                result = subprocess.run(["bash", str(root / "scripts/ci-real-daemon-tests.sh")],
                                        capture_output=True, text=True, env={**env, "FIXTURE_EXIT": str(code)})
                self.assertEqual(result.returncode, code, result.stdout + result.stderr)
                self.assertNotIn("cookie-unseen", result.stdout + result.stderr)
                self.assertFalse(list(base.glob("aft-real-daemon.*")), "raw fixture must be removed")
                if not code:
                    self.assertFalse(export.exists(), "do not retain reports from passing gates")
            logs = {file.name: file.read_text() for file in export.glob("*/*/*") if file.is_file()}
            self.assertEqual(set(logs), {"daemon.log", "modules.log", "test.stderr.log", "timeline.log"})
            self.assertIn("route.open accepted", logs["daemon.log"])
            self.assertIn("panic at tool_provider_subc_e2e.rs:1:2", logs["test.stderr.log"])
            self.assertIn("panic at tool_provider_subc_e2e/hosted_meaning.rs:83:9 (message omitted)",
                          logs["test.stderr.log"])
            self.assertIn("module_warming", logs["test.stderr.log"])
            self.assertIn("aft_stderr WARN (details omitted)", logs["modules.log"])
            self.assertEqual(logs["timeline.log"].count("aft_authenticated"), 2)
            for phase in ("test_start", "image_deploy_start", "daemon_connection_published", "aft_authenticated",
                          "aft_ready", "daemon_route_accepted_aft", "test_exit 7"):
                self.assertIn(phase, logs["timeline.log"])
            for log in logs.values():
                self.assertNotIn("cookie-unseen", log)
                self.assertLessEqual(len(log.encode()), 128 * 1024)

    @unittest.skipUnless(sys.platform == "linux", "daemon runner uses GNU stat")
    def test_real_daemon_gate_rejects_insecure_ancestors_before_running_tests(self) -> None:
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory) / "writable"
            base.mkdir(mode=0o777)
            base.chmod(0o777)
            result = subprocess.run(
                ["bash", str(root / "scripts/ci-real-daemon-tests.sh")],
                capture_output=True, text=True, env={**os.environ, "RUNNER_TEMP": str(base)},
            )
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn(f"Insecure daemon fixture ancestor: {base} (mode 777)", result.stderr)
            self.assertNotIn("Building and running", result.stdout)
            self.assertEqual(list(base.iterdir()), [], "failed preflight must clean up its private directory")

    def test_linux_archive_covers_units_and_proves_the_uploaded_inventory(self) -> None:
        archive = self.jobs["unit-linux-nextest-archive"]
        commands = "\n".join(step.get("run", "") for step in archive["steps"])
        self.assertIn("--workspace --lib --bins --tests -E '(kind(lib) | kind(bin) | kind(test)) - binary(=watcher_integration)'", commands)
        proofs = self.jobs["unit-linux-inventory-proof"]
        self.assertEqual(proofs["needs"], ["unit-linux-nextest-archive", "unit-linux-native-inputs"])
        proof = next(step for step in proofs["steps"] if step.get("run") == "python3 scripts/rust-test-inventory-proof.py")
        self.assertEqual(proof["env"]["AFT_NEXTEST_ARCHIVE_FILE"], "${{ runner.temp }}/linux-nextest.tar.zst")
        self.assertEqual(proof["env"]["AFT_PROOF_VERIFY_INVENTORY"], "${{ runner.temp }}/linux-source-inventory.json")
        probes = self.jobs["unit-linux-archive-probes"]
        self.assertEqual(probes["needs"], "unit-linux-nextest-archive")
        for probe in ("platform_verifier_tls_client_subprocess", "panic_hook_preserves_default_backtrace_behavior_and_persists"):
            self.assertNotIn(probe, commands)
            steps = [step for step in probes["steps"] if probe in step.get("run", "")]
            self.assertEqual(len(steps), 1)
            self.assertIn('cargo nextest run --archive-file "$RUNNER_TEMP/linux-nextest.tar.zst"', steps[0]["run"])
            self.assertNotIn("--partition", steps[0]["run"])

    def test_linux_unit_shards_only_execute_archive_partitions(self) -> None:
        shard = self.jobs["unit-linux-libtest-shard"]
        self.assertEqual(shard["needs"], "unit-linux-nextest-archive")
        self.assertEqual(shard["strategy"]["matrix"]["shard"], ["1", "2", "3"])
        self.assertEqual(shard["strategy"]["fail-fast"], "false")
        self.assertEqual(shard["runs-on"], "ubuntu-24.04")
        gate = next(step for step in shard["steps"] if step.get("run") == "./scripts/rust-test-gate.sh")
        self.assertEqual(gate["env"]["AFT_GATE_PHASES"], "lib-shard")
        self.assertEqual(gate["env"]["AFT_UNIT_TEST_RUNNER"], "nextest")
        self.assertEqual(gate["env"]["AFT_NEXTEST_PARTITION"], "time:${{ matrix.shard }}/3")
        self.assertEqual(gate["env"]["AFT_NEXTEST_ARCHIVE_FILE"], "${{ runner.temp }}/linux-nextest.tar.zst")
        download = next(step for step in shard["steps"] if step.get("uses") == "./.github/actions/download-artifact-retry")
        self.assertEqual(download["with"]["name"], "linux-nextest-archive")

    def test_required_linux_check_aggregates_shards_and_preserves_isolated_phases(self) -> None:
        summary = self.jobs["unit-linux-summary"]
        self.assertEqual(summary["name"], "Unit tests (Linux)")
        self.assertEqual(workflow_gates.landing_condition(summary["if"]), "${{ always() && !inputs.windows_arm64_only && github.event_name != 'pull_request' }}")
        self.assertEqual(set(summary["needs"]), {
            "unit-linux", "unit-linux-nextest-archive", "unit-linux-libtest-shard",
            "unit-linux-nextest", "unit-linux-nextest-2", "unit-linux-nextest-3",
            "unit-linux-native-inputs", "unit-linux-default-guards",
            "unit-linux-archive-probes", "unit-linux-inventory-proof",
            "unit-linux-windows-gnu-check",
        })
        check = next(step for step in summary["steps"] if "needs" in step.get("env", {}).get("NEEDS", ""))
        self.assertIn("result", check["run"])
        self.assertIn("success", check["run"])
        for result in ("success", "failure", "cancelled", "skipped"):
            with self.subTest(result=result):
                needs = {name: {"result": "success"} for name in summary["needs"]}
                needs["unit-linux-libtest-shard"]["result"] = result
                proc = subprocess.run(
                    ["bash", "-c", check["run"]], capture_output=True, text=True,
                    env={**os.environ, "NEEDS": json.dumps(needs)},
                )
                self.assertEqual(proc.returncode == 0, result == "success", proc.stdout + proc.stderr)
        gate = next(step for step in self.jobs["unit-linux"]["steps"] if step.get("run") == "./scripts/rust-test-gate.sh")
        self.assertEqual(gate["env"]["AFT_GATE_PHASES"], "watcher,conformance")


WINDOWS_PAGEFILE_ACTION = "./.github/actions/windows-ci-pagefile"
HOSTED_WINDOWS_LABEL = re.compile(r"\bwindows-(?:latest|\d+)(?:-[\w-]+)?\b")


def uses_hosted_windows(job: dict) -> bool:
    runner = job.get("runs-on", "")
    if isinstance(runner, dict):
        runner = runner.get("labels", "")
    if "self-hosted" in runner:
        return False
    if HOSTED_WINDOWS_LABEL.search(str(runner)):
        return True
    matrix = (job.get("strategy") or {}).get("matrix") or {}
    if not isinstance(matrix, dict):
        return False
    for axis in re.findall(r"\bmatrix\.(\w+)", str(runner)):
        labels = [matrix.get(axis, []), *(row.get(axis, "") for row in matrix.get("include", []))]
        if HOSTED_WINDOWS_LABEL.search(str(labels)):
            return True
    return False


def step_uses_hosted_cargo(step: dict) -> bool:
    for nested in expanded_steps([step]):
        condition = nested.get("if") or ""
        if "runner.environment == 'self-hosted'" in condition and "||" not in condition:
            continue
        if CARGO_STEP.search(nested.get("run") or ""):
            return True
    return False


class TrainResultWorkflowTests(unittest.TestCase):
    """Main skips its heavy jobs only for a train's result, and nothing else ever does."""

    # These look at the commit or at the pull request itself, or run a manual comparison.
    ALWAYS = {"landing-policy", "release-notices", "pr-checks", "train-result"}
    MANUAL = {"unit-linux-storm-profile-probe"}

    def setUp(self) -> None:
        self.tests = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))["jobs"]
        self.suites = {name: workflow_gates.parse_workflow(str(REPO_ROOT / self.tests[name]["uses"]))["jobs"]
                       for name in ("unit", "unit-windows-arm64", "e2e")}

    @staticmethod
    def runs(condition: str, **values: object) -> bool:
        """Evaluate a job condition; a name without a value is an error."""
        text = condition.strip().removeprefix("${{").removesuffix("}}")
        names = {"always()": True, "cancelled()": False, "inputs.windows_arm64_only": False,
                 "inputs.pr_platform_advisory": False, "inputs.reuse_train": False,
                 "github.event_name": "push", "github.ref": "refs/heads/train/post1",
                 "needs.train-result.outputs.run_id": "", **values}
        text = re.sub(r"!(?!=)", " not ", text).replace("&&", " and ").replace("||", " or ")
        for name, value in sorted(names.items(), key=lambda item: -len(item[0])):
            text = re.sub(rf"(?<![\w.'/]){re.escape(name)}", repr(value), text)
        return bool(eval(text, {"__builtins__": {}}))  # noqa: S307 - text comes from this repository's workflows

    def heavy(self) -> list[tuple[str, str]]:
        return [(name, job["if"]) for name, job in self.tests.items() if name not in self.ALWAYS and "uses" not in job]

    def nested(self) -> list[tuple[str, str]]:
        return [(f"{caller}/{name}", job["if"]) for caller, jobs in self.suites.items()
                for name, job in jobs.items() if name not in self.MANUAL]

    def test_every_heavy_job_is_skipped_when_a_train_tested_the_same_files(self) -> None:
        main = {"github.ref": "refs/heads/main", "needs.train-result.outputs.run_id": "17"}
        for name, condition in self.heavy():
            with self.subTest(job=name):
                self.assertFalse(self.runs(condition, **main))
        self.assertFalse(self.runs(self.tests["sandbox-acceptance"]["if"], **main))
        for name, condition in self.nested():
            with self.subTest(job=name):
                self.assertFalse(self.runs(condition, **{**main, "inputs.reuse_train": True}))

    def test_every_job_runs_without_a_train_result(self) -> None:
        for event, ref in (("push", "refs/heads/main"), ("push", "refs/heads/train/post1"),
                           ("push", "refs/heads/release/0.74"), ("merge_group", "refs/heads/gh-readonly-queue/main/x"),
                           ("schedule", "refs/heads/main"), ("workflow_dispatch", "refs/heads/main")):
            values = {"github.event_name": event, "github.ref": ref}
            for name, condition in [*self.heavy(), *self.nested()]:
                with self.subTest(event=event, ref=ref, job=name):
                    self.assertTrue(self.runs(condition, **values))
            for name in self.suites:
                self.assertTrue(self.runs(self.tests[name]["if"], **values), name)

    def test_only_a_push_to_main_looks_for_a_train(self) -> None:
        job = self.tests["train-result"]
        self.assertTrue(self.runs(job["if"], **{"github.ref": "refs/heads/main"}))
        for event, ref in (("push", "refs/heads/train/post1"), ("push", "refs/heads/release/0.74"),
                           ("schedule", "refs/heads/main"), ("workflow_dispatch", "refs/heads/main"),
                           ("pull_request", "refs/pull/7/merge")):
            with self.subTest(event=event, ref=ref):
                self.assertFalse(self.runs(job["if"], **{"github.event_name": event, "github.ref": ref}))
        # Without an answer everything runs, so a fault must not turn main red.
        self.assertEqual(job["continue-on-error"], "true")
        self.assertEqual(job["outputs"], {"run_id": "${{ steps.find.outputs.run_id }}"})
        find = next(step for step in job["steps"] if step.get("id") == "find")
        self.assertEqual(find["run"], 'python3 scripts/lib/train_result.py find "$GITHUB_SHA" "$GITHUB_REPOSITORY"')

    def test_the_suites_take_the_answer_from_that_job_only(self) -> None:
        for name, job in self.tests.items():
            if name in self.ALWAYS:
                continue
            with self.subTest(job=name):
                needs = job["needs"] if isinstance(job["needs"], list) else [job["needs"]]
                self.assertIn("train-result", needs)
                # A skipped train-result would skip its dependents without one of these.
                self.assertRegex(job["if"], r"!cancelled\(\)|always\(\)")
        for name in self.suites:
            self.assertEqual(self.tests[name]["with"]["reuse_train"], "${{ needs.train-result.outputs.run_id != '' }}")
        for path in sorted((REPO_ROOT / ".github/workflows").glob("*.y*ml")):
            if path.name != "tests.yml":
                self.assertNotIn("reuse_train:", re.sub(r"(?s)\non:.*?\n(?=env:|jobs:|permissions:)", "\n", path.read_text()), path.name)


class WindowsUnitWorkflowTests(unittest.TestCase):
    def test_windows_pagefile_setup_precedes_cargo_in_every_hosted_workflow(self) -> None:
        # Reusable workflows own their runner and steps; scanning them directly also
        # covers jobs reached through Tests, the advisory workflow, and the nightly soak.
        for path in sorted((REPO_ROOT / ".github/workflows").glob("*.y*ml")):
            workflow = workflow_gates.parse_workflow(str(path))
            for name, job in workflow["jobs"].items():
                if not uses_hosted_windows(job):
                    continue
                steps = job.get("steps") or []
                first_cargo = next((i for i, step in enumerate(steps) if step_uses_hosted_cargo(step)), None)
                if first_cargo is None:
                    continue
                with self.subTest(workflow=path.name, job=name):
                    calls = [i for i, step in enumerate(steps) if step.get("uses") == WINDOWS_PAGEFILE_ACTION]
                    self.assertEqual(len(calls), 1, "expected one shared Windows pagefile setup step")
                    pagefile = calls[0]
                    self.assertLess(pagefile, first_cargo, "configure the pagefile before Cargo")
                    self.assertIn(steps[pagefile].get("if"), (None, "runner.os == 'Windows'"))
                    self.assertNotIn("continue-on-error", steps[pagefile])

    def test_windows_pagefile_setup_is_restricted_to_disposable_windows_runners(self) -> None:
        path = REPO_ROOT / WINDOWS_PAGEFILE_ACTION.removeprefix("./") / "action.yml"
        runs = workflow_gates.parse_workflow(str(path))["runs"]
        self.assertEqual(runs["using"], "composite")
        steps = runs["steps"]
        self.assertEqual(len(steps), 1)
        self.assertEqual(steps[0]["if"], "runner.os == 'Windows' && runner.environment == 'github-hosted'")
        self.assertEqual(steps[0]["shell"], "pwsh")
        self.assertNotIn("continue-on-error", steps[0])

    def test_windows_defender_tuning_is_shared_and_hosted_only(self) -> None:
        root = Path(__file__).resolve().parents[2]
        path = root / ".github/actions/windows-ci-defender/action.yml"
        action = workflow_gates.parse_workflow(str(path))
        self.assertEqual(action["runs"]["using"], "composite")
        steps = action["runs"]["steps"]
        self.assertEqual(len(steps), 2)
        self.assertEqual(steps[0]["shell"], "pwsh")
        self.assertEqual(steps[0]["if"], "runner.environment == 'github-hosted'")
        script = steps[0]["run"]
        self.assertIn("$env:RUNNER_ENVIRONMENT -ne 'github-hosted'", script)
        self.assertLess(script.index("throw"), script.index("Add-MpPreference"))
        for path in ("$env:GITHUB_WORKSPACE", "$env:TEMP", "$env:RUNNER_TEMP", "$env:USERPROFILE"):
            self.assertIn(path, script)
        self.assertIn("'.cargo'", script)
        self.assertIn("Add-MpPreference -ExclusionPath $paths", script)
        self.assertIn("Set-MpPreference -DisableRealtimeMonitoring $true", script)
        self.assertIn("Get-MpComputerStatus", script)
        self.assertNotIn("SilentlyContinue", script)
        # The second step starts Windows PowerShell once on hosted runners so
        # tests that launch powershell.exe don't pay the image's first start.
        warm = steps[1]
        self.assertEqual(warm["if"], "runner.environment == 'github-hosted'")
        self.assertIn("powershell.exe -NoProfile -NonInteractive", warm["run"])

    def test_every_windows_ci_lane_retains_the_hosted_only_defender_action(self) -> None:
        root = Path(__file__).resolve().parents[2]
        action = "./.github/actions/windows-ci-defender"
        calls = []
        for filename in ("_unit-suite.yml", "_e2e-suite.yml"):
            suite = workflow_gates.parse_workflow(str(root / ".github/workflows" / filename))
            for name, job in suite["jobs"].items():
                steps = job.get("steps", [])
                direct = [i for i, step in enumerate(steps) if step.get("uses") == action]
                if job.get("runs-on") not in ("windows-2025", WINDOWS_UNIT_RUNNER):
                    self.assertEqual(direct, [], name)
                    continue
                shared = [step for step in steps if step.get("uses") == "./.github/actions/integration-shard"]
                if shared:
                    self.assertEqual(shared[0]["with"]["platform"], "windows")
                else:
                    # Jobs that run tests move TEMP first, so that the exclusions cover it.
                    moved = [i for i, step in enumerate(steps) if step.get("uses") == "./.github/actions/windows-ci-temp"]
                    self.assertEqual(moved, [5] if name in ("unit-windows-libtest-shard", "unit-windows-watcher") else [], name)
                    self.assertEqual(direct, [5 + len(moved)], name)
                    self.assertNotIn("continue-on-error", steps[direct[0]])
                    calls.append(name)
        self.assertEqual(set(calls), {
            "unit-windows-nextest-archive", "unit-windows-libtest-shard", "unit-windows-watcher",
            "unit-windows-native-inputs", "unit-windows-inventory-proof",
            "unit-windows-check", "unit-windows-bash", "e2e-windows",
        })
        shared = workflow_gates.parse_workflow(str(root / ".github/actions/integration-shard/action.yml"))
        for step, uses in zip(shared["runs"]["steps"], ("./.github/actions/windows-ci-temp", action)):
            self.assertEqual(step["uses"], uses)
            self.assertEqual(step["if"], "inputs.platform == 'windows'")
            self.assertNotIn("continue-on-error", step)

    def test_temp_moves_only_to_a_drive_where_the_tests_keep_their_meaning(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/windows-ci-temp/action.yml"))
        [step] = action["runs"]["steps"]
        self.assertEqual(step["if"], "runner.os == 'Windows' && runner.environment == 'github-hosted'")
        script = step["run"]
        # Several tests check short names (RUNNER~1) and skip on a drive without them.
        order = [script.index(part) for part in ("DriveType = 3", "8dot3name set D: 0", "-notmatch '~\\d'",
                                                 "/inheritance:r", "$env:GITHUB_ENV", "TEMP stays at")]
        self.assertEqual(order, sorted(order))

    def test_windows_serial_probes_run_once_in_archive_builder(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        archive = suite["jobs"]["unit-windows-nextest-archive"]
        commands = [step.get("run", "") for step in archive["steps"]]
        build = next(i for i, command in enumerate(commands) if command.startswith("cargo nextest archive "))
        self.assertIn(" --workspace --lib --bins --tests -E ", commands[build])
        self.assertIn("kind(lib)", commands[build])
        upload = next(i for i, step in enumerate(archive["steps"]) if step.get("uses") == UPLOAD_RETRY)

        for probe in ("tls", "backtrace"):
            command = f'python scripts/ci-windows-probes.py --archive-file "$env:WINDOWS_NEXTEST_ARCHIVE" --probe {probe}'
            matches = [i for i, script in enumerate(commands) if command in script.splitlines()]
            self.assertEqual(len(matches), 1, f"archive must run {probe} exactly once")
            self.assertLess(build, matches[0])
            self.assertLess(matches[0], upload)
            for job_id in suite["jobs"]:
                if job_id.startswith("unit-windows-") and job_id != "unit-windows-nextest-archive":
                    self.assertNotIn("ci-windows-probes.py", workflow_job(job_id))
        for command in commands:
            self.assertEqual(cargo_test_execution_lines(command), [], command)
        native = suite["jobs"]["unit-windows-native-inputs"]
        self.assertNotIn("needs", native)
        audit = next(step for step in native["steps"] if step.get("name") == "Audit native engine compiler inputs (Windows)")
        lines = audit["run"].splitlines()
        self.assertIsNotNone(ENGINE_SOURCE_AUDIT.fullmatch("\n".join(lines[-4:-2])))
        self.assertEqual(lines[-2:], [
            "python crates/aft-engine/checks/github-fixture-copies.py",
            "python crates/aft-engine/checks/shell-fixture-copies.py",
        ])
        self.assertNotIn("CARGO_TARGET_DIR", audit.get("env", {}))
        python = next(i for i, step in enumerate(archive["steps"]) if step.get("uses") == "actions/setup-python@v6")
        tls = next(i for i, step in enumerate(archive["steps"]) if "--probe tls" in step.get("run", ""))
        self.assertEqual(archive["steps"][python]["with"]["python-version"], "3.14")
        self.assertLess(python, tls)

    def test_only_compile_only_cargo_test_followed_by_engine_audit_is_allowed(self) -> None:
        build = ('cargo test --locked --workspace --no-run --features wasm-grammars,test-hooks '
                 '--message-format=json > "$env:RUNNER_TEMP/aft-engine-build.jsonl"')
        audit = 'python crates/aft-engine/checks/source-inputs.py "$env:RUNNER_TEMP/aft-engine-build.jsonl"'
        self.assertEqual(cargo_test_execution_lines(f"{build}\n{audit}"), [])
        executes = build.replace(" --no-run", "")
        self.assertEqual(cargo_test_execution_lines(f"{executes}\n{audit}"), [executes])
        self.assertEqual(cargo_test_execution_lines(build), [build])

    def test_windows_libtest_shards_select_only_archive_partitions(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        shard = suite["jobs"]["unit-windows-libtest-shard"]
        gate = next(step for step in shard["steps"] if "./scripts/rust-test-gate.sh" in step.get("run", ""))
        self.assertEqual(gate["env"]["AFT_GATE_PHASES"], "lib-shard")
        self.assertEqual(gate["env"]["AFT_UNIT_TEST_RUNNER"], "nextest")
        self.assertEqual(gate["env"]["AFT_NEXTEST_PARTITION"], "time:${{ matrix.shard }}/9")
        self.assertEqual(gate["env"]["AFT_NEXTEST_ARCHIVE_FILE"], "${{ env.AFT_CI_ARCHIVE_DIR }}/windows-nextest.tar.zst")
        self.assertEqual(shard["needs"], "unit-windows-nextest-archive")

    def test_windows_tests_run_hosted_without_narli_machine_state(self) -> None:
        suite = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_unit-suite.yml"))
        e2e = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_e2e-suite.yml"))
        jobs = suite["jobs"]
        hosted = {name: jobs[name] for name in (
            "unit-windows-nextest-archive", "unit-windows-libtest-shard", "unit-windows-watcher",
            "unit-windows-native-inputs", "unit-windows-inventory-proof",
            "unit-windows-cargo", "unit-windows-cargo-2", "unit-windows-cargo-3",
            "unit-windows-check", "unit-windows-bash",
        )}
        hosted["e2e-windows"] = e2e["jobs"]["e2e-windows"]
        for name, job in hosted.items():
            with self.subTest(job=name):
                self.assertEqual(job["runs-on"], "windows-2025" if name == "e2e-windows" else WINDOWS_UNIT_RUNNER)
                # These runners have four processors, 16 GB and a 32 GB paging file.
                self.assertNotIn("CARGO_BUILD_JOBS", job.get("env", {}))
                self.assertNotIn("AFT_CI_TARGET_DIR", str(job))
                self.assertNotIn("--legacy-msvc-profile-dir", str(job))
                self.assertFalse(any(
                    step.get("with", {}).get("phase") == "cleanup"
                    for step in job["steps"] if step.get("uses") == "./.github/actions/native-ci-state"
                ))

        for name in (
            "unit-windows-nextest-archive", "unit-windows-watcher",
            "unit-windows-native-inputs", "unit-windows-bash", "e2e-windows",
        ):
            with self.subTest(job=name, setting="stored dependencies"):
                uses = [step.get("uses", "") for step in hosted[name]["steps"]]
                self.assertIn("./.github/actions/deps-cache-restore", uses)

        warning_checks = [
            step for step in hosted["unit-windows-check"]["steps"]
            if step.get("env", {}).get("RUSTFLAGS") == "-D warnings"
        ]
        self.assertEqual(len(warning_checks), 2)
        self.assertTrue(all("cargo check " in step["run"] for step in warning_checks))

        for workflow in (suite, e2e):
            for name, job in workflow["jobs"].items():
                with self.subTest(job=name):
                    self.assertNotIn("narli", str(job.get("runs-on", "")))
                    self.assertNotIn("narli", str(job.get("strategy", {})))

    def test_windows_release_builds_and_shipped_e2e_run_hosted(self) -> None:
        release = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/release.yml"))
        for job_id, name, runner in (
            ("build-win32-arm64", "Build Windows ARM64", "windows-11-arm"),
            ("build-win32-x64", "Build Windows x64", "windows-11-arm"),
            ("e2e-win32-x64", "Shipped E2E (Windows x64)", "windows-2025"),
        ):
            with self.subTest(job=job_id):
                job = release["jobs"][job_id]
                self.assertEqual(job["name"], name)
                self.assertEqual(job["runs-on"], runner)

    def test_hosted_windows_git_path_precedes_every_command(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/native-ci-state/action.yml"))
        steps = action["runs"]["steps"]
        path_setup = next(
            i for i, step in enumerate(steps)
            if step.get("name") == "Prefer Git for Windows tools on hosted runners"
        )
        step = steps[path_setup]
        self.assertEqual(step["shell"], "pwsh")
        self.assertEqual(
            step["if"],
            "runner.os == 'Windows' && runner.environment == 'github-hosted'",
        )
        self.assertEqual(step["run"], "python scripts/ci-native-state.py windows-git-path")
        for i, command in enumerate(steps):
            if command.get("shell") == "bash" and "runner.environment == 'self-hosted'" not in command.get("if", ""):
                self.assertLess(path_setup, i)

        for filename in ("_unit-suite.yml", "_e2e-suite.yml"):
            workflow = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows" / filename))
            for name, job in workflow["jobs"].items():
                if job.get("runs-on") not in ("windows-2025", WINDOWS_UNIT_RUNNER):
                    continue
                with self.subTest(job=name):
                    steps = job["steps"]
                    setup = next(
                        i for i, step in enumerate(steps)
                        if step.get("uses") == "./.github/actions/native-ci-state"
                    )
                    python = next(
                        i for i, step in enumerate(steps)
                        if step.get("uses") == "actions/setup-python@v6"
                    )
                    self.assertLess(python, setup)
                    for i, step in enumerate(steps):
                        if "run" in step:
                            self.assertLess(setup, i, f"{name}: command runs before Git for Windows PATH setup")


class WindowsArm64WorkflowTests(unittest.TestCase):
    LANES = {
        "unit-windows-nextest-archive", "unit-windows-libtest-shard", "unit-windows-watcher",
        "unit-windows-native-inputs", "unit-windows-inventory-proof",
        "unit-windows-cargo", "unit-windows-cargo-2", "unit-windows-cargo-3",
        "unit-windows-check", "unit-windows-bash",
    }

    def setUp(self) -> None:
        self.suite = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_unit-suite.yml"))

    def test_watcher_has_time_for_a_build_without_stored_results(self) -> None:
        self.assertEqual(self.suite["jobs"]["unit-windows-watcher"]["timeout-minutes"], "40")

    def test_tests_calls_arm64_without_masking_failures_or_duplicating_main_runs(self) -> None:
        self.assertFalse((REPO_ROOT / ".github/workflows/windows-arm64.yml").exists())
        tests = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        caller = tests["jobs"]["unit-windows-arm64"]
        self.assertEqual(workflow_gates.landing_condition(caller["if"]), "${{ github.event_name != 'pull_request' }}")
        self.assertEqual(caller["uses"], "./.github/workflows/_unit-suite.yml")
        self.assertEqual(caller["with"]["windows_arm64_only"], "true")
        self.assertNotIn("continue-on-error", caller)
        required = (REPO_ROOT / ".github/required-checks.txt").read_text().splitlines()
        self.assertFalse(any(check.startswith(f"{caller['name']} / ") for check in required))
        mode = self.suite["on"]["workflow_call"]["inputs"]["windows_arm64_only"]
        self.assertEqual(mode["type"], "boolean")
        self.assertEqual(mode["default"], "false")
        self.assertEqual(mode["required"], "false")
        self.assertNotIn("windows_arm64_only", tests["jobs"]["unit"].get("with", {}))

    def test_required_windows_check_rejects_a_failed_arm64_suite(self) -> None:
        tests = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        aggregate = tests["jobs"]["unit-windows-libtest"]
        self.assertEqual(aggregate["name"], "Unit / Cargo libtest + watcher (Windows)")
        self.assertEqual(aggregate["needs"], ["train-result", "unit", "unit-windows-arm64"])
        self.assertEqual(workflow_gates.landing_condition(aggregate["if"]), "${{ always() && github.event_name != 'pull_request' }}")
        outputs = self.suite["on"]["workflow_call"]["outputs"]
        step = aggregate["steps"][0]
        self.assertEqual(step["env"]["ARM64_SUITE"], "${{ needs.unit-windows-arm64.result }}")
        collector = self.suite["jobs"]["unit-windows-results"]
        self.assertEqual(set(collector["needs"]), {
            "unit-windows-nextest-archive", "unit-windows-libtest-shard", "unit-windows-watcher",
            "unit-windows-native-inputs", "unit-windows-inventory-proof",
        })
        self.assertIn("always()", collector["if"])
        for lane, output, collected in (
            ("X64_ARCHIVE", "windows_archive_result", "archive"),
            ("X64_LIBTEST", "windows_libtest_result", "libtest"),
            ("X64_WATCHER", "windows_watcher_result", "watcher"),
            ("X64_ARCHIVE_CHECKS", "windows_archive_checks_result", "checks"),
        ):
            self.assertEqual(outputs[output]["value"], f"${{{{ jobs.unit-windows-results.outputs.{collected} }}}}")
            self.assertEqual(step["env"][lane], f"${{{{ needs.unit.outputs.{output} }}}}")
        self.assertEqual(collector["outputs"]["checks"],
                         "${{ needs.unit-windows-native-inputs.result == 'success' && needs.unit-windows-inventory-proof.result == 'success' && 'success' || 'failure' }}")
        green = dict.fromkeys(step["env"], "success")
        for overrides, expected in (({}, 0), ({"ARM64_SUITE": "failure"}, 1), ({"X64_LIBTEST": ""}, 1),
                                    ({"X64_ARCHIVE_CHECKS": "failure"}, 1)):
            with self.subTest(overrides=overrides):
                result = subprocess.run(["bash", "-c", step["run"]], env={**os.environ, **green, **overrides},
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, expected, result.stdout + result.stderr)

    def test_windows_artifact_uploads_and_shard_downloads_use_the_runner_architecture(self) -> None:
        jobs = self.suite["jobs"]
        for job_id, action, name in (
            ("unit-windows-nextest-archive", UPLOAD_RETRY, WINDOWS_ARCHIVE_ARTIFACT),
            ("unit-windows-inventory-proof", DOWNLOAD_RETRY, WINDOWS_ARCHIVE_ARTIFACT),
            ("unit-windows-libtest-shard", DOWNLOAD_RETRY, WINDOWS_ARCHIVE_ARTIFACT),
            ("unit-windows-libtest-shard", UPLOAD_RETRY,
             "${{ runner.arch == 'ARM64' && 'windows-arm64' || 'windows' }}-libtest-shard-${{ matrix.shard }}-log"),
            ("unit-windows-watcher", UPLOAD_RETRY,
             "${{ runner.arch == 'ARM64' && 'windows-arm64' || 'windows' }}-watcher-conformance-log"),
        ):
            with self.subTest(job=job_id, action=action):
                names = [step["with"]["name"] for step in jobs[job_id]["steps"] if step.get("uses") == action
                         and not step["with"]["name"].endswith("-source-inventory")]
                self.assertEqual(names, [name])

    def test_arm64_mode_runs_every_windows_unit_lane_and_no_other_jobs(self) -> None:
        jobs = self.suite["jobs"]
        self.assertEqual({name for name, job in jobs.items() if SKIP_ON_ARM64 not in job["if"]},
                         self.LANES | {"unit-windows-results"})
        for name in self.LANES:
            with self.subTest(job=name):
                job = jobs[name]
                self.assertEqual(job["runs-on"], WINDOWS_UNIT_RUNNER)
                if name == "unit-windows-bash":
                    self.assertEqual(job["continue-on-error"], "${{ !inputs.windows_arm64_only }}")
                else:
                    self.assertNotIn("continue-on-error", job)

    def test_a_named_rust_version_is_the_one_that_is_installed(self) -> None:
        # The action's version refs (`@1.100.1`) ignore a `toolchain` input; only `@master` reads it.
        paths = [*(REPO_ROOT / ".github").rglob("*.yml")]
        self.assertGreater(len(paths), 20)
        for path in paths:
            document = workflow_gates.parse_workflow(str(path))
            jobs = document.get("jobs", {}).values()
            steps = [*(document.get("runs", {}).get("steps") or []), *(step for job in jobs for step in job.get("steps", []))]
            for step in steps:
                action, _, ref = str(step.get("uses", "")).partition("@")
                if action != "dtolnay/rust-toolchain":
                    continue
                with self.subTest(file=path.name, ref=ref):
                    self.assertRegex(ref, r"^(master|1\.\d+(\.\d+)?)$")
                    self.assertEqual(ref == "master", "toolchain" in (step.get("with") or {}))

    def test_arm64_uses_native_toolchain_and_arch_specific_caches(self) -> None:
        setup = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/windows-unit-rust/action.yml"))
        rust = setup["runs"]["steps"][0]["with"]
        self.assertEqual(rust["toolchain"], "${{ runner.arch == 'ARM64' && '1.100.1-aarch64-pc-windows-msvc' || '1.100.1' }}")
        self.assertEqual(rust["targets"], WINDOWS_UNIT_RUST_TARGET)
        for name in self.LANES:
            with self.subTest(job=name):
                job = self.suite["jobs"][name]
                steps = job["steps"]
                native_state = next(step for step in steps if step.get("uses") == NATIVE_STATE_SETUP["uses"])
                self.assertEqual(native_state, WINDOWS_UNIT_NATIVE_STATE_SETUP)
                bun = next(step for step in steps if step.get("uses") == "./.github/actions/setup-bun")
                self.assertEqual(bun["with"]["bun-version-file"], ".bun-version")
                self.assertEqual(bun["with"]["no-cache"], "true")
                node = next(step for step in steps if step.get("uses") == "actions/setup-node@v5")
                self.assertEqual(node["with"]["package-manager-cache"], "false")
                if any(step.get("uses") == "./.github/actions/integration-shard" for step in steps):
                    continue
                if name == "unit-windows-inventory-proof":
                    continue
                # The shards run archived tests, and the warning check compiles
                # with other flags: neither could use the stored folder.
                if name in ("unit-windows-libtest-shard", "unit-windows-check"):
                    continue
                stored = next(step for step in steps if step.get("uses") == "./.github/actions/deps-cache-restore")
                self.assertEqual(stored["with"]["folder"],
                                 "${{ inputs.windows_arm64_only && 'windows-arm64-dev' || 'windows-x64-dev' }}")


class UnitShardPartitionCountTests(unittest.TestCase):
    """Each inventory proof must partition lib/bin tests the way its shards do.

    The shard matrix size, the nextest partition spec and the proof's
    AFT_UNIT_PARTITION_COUNT are written separately in the workflow. If they
    disagree, shards may skip tests or the proof may check a split that no
    shard runs. The shard job's displayed name must also show the matrix size.
    """

    # (libtest shard job, job whose step runs the inventory proof)
    LANES = (
        ("unit-linux-libtest-shard", "unit-linux-inventory-proof"),
        ("unit-macos-libtest-shard", "unit-macos-inventory-proof"),
        ("unit-windows-libtest-shard", "unit-windows-inventory-proof"),
    )

    def setUp(self) -> None:
        root = Path(__file__).resolve().parents[2]
        self.jobs = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))["jobs"]

    def test_proof_partition_count_matches_each_shard_matrix(self) -> None:
        for shard_job, proof_job in self.LANES:
            with self.subTest(shard_job=shard_job):
                job = self.jobs[shard_job]
                shards = job["strategy"]["matrix"]["shard"]
                count = len(shards)
                self.assertEqual(shards, [str(index) for index in range(1, count + 1)])
                self.assertEqual(job["strategy"]["max-parallel"], str(count))
                self.assertTrue(
                    job["name"].startswith(f"Cargo libtest shard ${{{{ matrix.shard }}}}/{count} ("),
                    job["name"],
                )
                gate = next(step for step in job["steps"] if "./scripts/rust-test-gate.sh" in step.get("run", ""))
                self.assertEqual(gate["env"]["AFT_NEXTEST_PARTITION"], f"time:${{{{ matrix.shard }}}}/{count}")
                proof = next(
                    step for step in self.jobs[proof_job]["steps"]
                    if "scripts/rust-test-inventory-proof.py" in step.get("run", "")
                )
                self.assertEqual(proof["env"].get("AFT_UNIT_PARTITION_COUNT"), str(count))

    def test_split_subc_targets_share_a_lane_with_the_windows_inventory_proof(self) -> None:
        key = "AFT_NEXTEST_SUBC_SPLIT_IN_UNIT_SHARDS"
        for job, marker in (
            ("unit-windows-libtest-shard", "AFT_NEXTEST_PARTITION"),
            ("unit-windows-native-inputs", "AFT_PROOF_CAPTURE_INVENTORY"),
            ("unit-windows-inventory-proof", "AFT_PROOF_VERIFY_INVENTORY"),
        ):
            env = next(step["env"] for step in self.jobs[job]["steps"] if marker in step.get("env", {}))
            self.assertEqual(env.get(key), "1", job)
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/integration-shard/action.yml"))
        steps = {step["if"]: step for step in action["runs"]["steps"] if "./scripts/rust-test-gate.sh" in step.get("run", "")}
        self.assertEqual(steps["inputs.platform == 'windows'"]["env"].get(key), "1")
        self.assertNotIn(key, steps["inputs.platform != 'windows'"]["env"])

    def test_combined_archive_requires_its_source_capture_and_stamp(self) -> None:
        for platform, python in (("linux", "python3"), ("windows", "python")):
            with self.subTest(platform=platform):
                archive_job = f"unit-{platform}-nextest-archive"
                source_job = f"unit-{platform}-native-inputs"
                proof = self.jobs[f"unit-{platform}-inventory-proof"]
                self.assertEqual(proof["needs"], [archive_job, source_job])
                self.assertNotIn("needs", self.jobs[source_job])
                capture = next(step for step in self.jobs[source_job]["steps"]
                               if "AFT_PROOF_CAPTURE_INVENTORY" in step.get("env", {}))
                stamp = next(step for step in self.jobs[archive_job]["steps"]
                             if "AFT_PROOF_STAMP_ARCHIVE" in step.get("env", {}))
                compare = next(step for step in proof["steps"]
                               if "AFT_PROOF_VERIFY_INVENTORY" in step.get("env", {}))
                for step in (capture, stamp, compare):
                    self.assertEqual(step["run"], f"{python} scripts/rust-test-inventory-proof.py")
                    self.assertNotIn("continue-on-error", step)
                self.assertEqual(capture["env"]["AFT_PROOF_CAPTURE_INVENTORY"], compare["env"]["AFT_PROOF_VERIFY_INVENTORY"])
                self.assertEqual(stamp["env"]["AFT_NEXTEST_ARCHIVE_FILE"], compare["env"]["AFT_NEXTEST_ARCHIVE_FILE"])

    def test_combined_archive_refuses_different_provenance_and_test_multiplicity(self) -> None:
        import ast

        names = {"require_exact_keys", "verify_combined_archive"}
        nodes: list[ast.stmt] = [node for node in ast.parse(PROOF_TEXT).body
                                 if isinstance(node, ast.FunctionDef) and node.name in names]
        stamp = {"commit": "1" * 40, "sha256": "a" * 64}
        namespace = {"Counter": Counter, "Path": Path, "json": json, "archive_stamp": lambda _: stamp}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), "rust-test-inventory-proof.py", "exec"), namespace)
        compare = namespace["require_exact_keys"]
        with self.assertRaisesRegex(ValueError, "extra/repeated 1"):
            compare("archive", ["lib|aft|case"], ["lib|aft|case", "lib|aft|case"])
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "combined.tar.zst"
            source = Path(tmp) / "source.json"
            source.write_text(json.dumps({"commit": "2" * 40}), encoding="utf-8")
            archive.with_suffix(".json").write_text(json.dumps(stamp), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "does not match this checkout"):
                namespace["verify_combined_archive"](archive, source)

    def _proof_partition_functions(self, list_calls: list[list[str]]) -> dict:
        """Load the proof's partition helpers with cargo replaced by a recorder."""
        import ast

        tree = ast.parse(PROOF_TEXT)
        wanted = {"INTEGRATION_PARTITION_COUNT", "unit_partition_count", "partition_nextest_entries", "shard_configs"}
        nodes = [
            node for node in tree.body
            if (isinstance(node, ast.FunctionDef) and node.name in wanted)
            or (isinstance(node, ast.Assign) and any(
                isinstance(target, ast.Name) and target.id in wanted for target in node.targets
            ))
        ]
        self.assertEqual(len(nodes), 4)
        namespace = {
            "os": os,
            "Path": Path,
            "rust_test_shards": unittest.mock.Mock(),
            "sys": __import__("sys"),
            "NextestEntry": object,
            "run_command": lambda command: list_calls.append(command) or "",
            "parse_nextest_list": lambda output, kinds=None, matching_tests_only=False: [],
        }
        exec(compile(ast.Module(body=nodes, type_ignores=[]), "rust-test-inventory-proof.py", "exec"), namespace)
        return namespace

    def test_proof_lists_one_partition_per_configured_shard(self) -> None:
        for env_value, expected in ((None, 3), ("5", 5), ("6", 6)):
            with self.subTest(env_value=env_value):
                calls: list[list[str]] = []
                proof = self._proof_partition_functions(calls)
                env = {key: value for key, value in os.environ.items() if key != "AFT_UNIT_PARTITION_COUNT"}
                if env_value is not None:
                    env["AFT_UNIT_PARTITION_COUNT"] = env_value
                with unittest.mock.patch.dict(os.environ, env, clear=True):
                    count = proof["unit_partition_count"]()
                self.assertEqual(count, expected)
                configs = proof["shard_configs"]("unit", count, ["list.json"], "/configs")
                self.assertEqual([call.args for call in proof["rust_test_shards"].write_config.call_args_list],
                                 [("unit", shard, expected, [Path("list.json")], Path(f"/configs/unit-{shard}.toml"))
                                  for shard in range(1, expected + 1)])
                partitions = proof["partition_nextest_entries"](["cargo", "nextest", "list", "--", "--skip", "x"], configs)
                self.assertEqual(len(partitions), expected)
                self.assertEqual([call[call.index("--config-file") + 1] for call in calls], [str(path) for path in configs])
                # The shard's configuration must stay ahead of the libtest `--` arguments.
                self.assertTrue(all(call.index("--config-file") < call.index("--") for call in calls))

    def test_proof_integration_partitions_match_the_integration_shard_action(self) -> None:
        self.assertEqual(self._proof_partition_functions([])["INTEGRATION_PARTITION_COUNT"], 3)

    def test_proof_cargo_list_captures_stdout_separately_from_diagnostics(self) -> None:
        import ast

        wanted_functions = {
            "resolve_shell_command", "capture_command", "run_cargo_list", "parse_cargo_list",
            "suite_name_from_artifact",
        }
        nodes = [
            node
            for node in ast.parse(PROOF_TEXT).body
            if isinstance(node, (ast.Import, ast.ImportFrom, ast.ClassDef))
            # Module constants only; the script's main flow also assigns at top level.
            or (isinstance(node, ast.Assign) and all(
                isinstance(target, ast.Name) and target.id.isupper() for target in node.targets
            ))
            or (isinstance(node, ast.FunctionDef) and node.name in wanted_functions)
        ]
        import types

        # dataclasses look up their defining module in sys.modules.
        module = types.ModuleType("rust_test_inventory_proof_under_test")
        module.__file__ = str(Path(__file__).resolve().parents[2] / "scripts/rust-test-inventory-proof.py")
        with unittest.mock.patch.dict(sys.modules, {module.__name__: module}):
            exec(compile(ast.Module(body=nodes, type_ignores=[]), "rust-test-inventory-proof.py", "exec"), module.__dict__)
        namespace = module.__dict__
        stdout = (
            "parser::tests::parses: test\n"
            "\n"
            "1 test, 0 benchmarks\n"
            "0 tests, 0 benchmarks\n"
            "src/lib.rs - documented (line 1): test\n"
            "1 test, 0 benchmarks\n"
        )
        stderr = (
            # The hosted Windows manifest lint ends with an unindented help line.
            "warning: unused dependency `rustc-demangle`\n"
            "  --> crates\\aft-base\\Cargo.toml:39:1\n"
            "   |\n"
            "   = note: `cargo::unused_dependencies` is set to `warn` by default\n"
            "help: consider removing the dependency on `rustc-demangle`\n"
            "     Running unittests src\\lib.rs (target\\debug\\deps\\aft_engine-0123abcd.exe)\n"
            "         LINK : warning LNK4217: symbol 'wasm_engine_delete' is imported\n"
            "     Running unittests src\\main.rs (target\\debug\\deps\\aft-1234abcd.exe)\n"
            "   Doc-tests aft_engine\n"
        )
        command = ["cargo", "test", "--", "--list"]
        completed = subprocess.CompletedProcess(command, 0, stdout, stderr)
        with unittest.mock.patch("subprocess.run", return_value=completed) as run:
            entries = namespace["run_cargo_list"](command)
        self.assertEqual(run.call_args.kwargs["stdout"], subprocess.PIPE)
        self.assertEqual(run.call_args.kwargs["stderr"], subprocess.PIPE)
        self.assertEqual(
            [(entry.kind, entry.suite, entry.name) for entry in entries],
            [("lib", "aft_engine", "parser::tests::parses"),
             ("doc", "aft_engine", "src/lib.rs - documented (line 1)")],
        )
        with self.assertRaisesRegex(RuntimeError, "unrecognized cargo list line: unexpected"):
            namespace["parse_cargo_list"]("unexpected\n" + stdout, stderr)
        with self.assertRaisesRegex(RuntimeError, "unrecognized cargo list line: help:"):
            namespace["parse_cargo_list"]("help: consider removing the dependency\n" + stdout, stderr)
        with self.assertRaisesRegex(RuntimeError, "lists 1 tests, expected 2"):
            namespace["parse_cargo_list"](stdout.replace("1 test,", "2 tests,", 1), stderr)

    def test_inventory_proof_resolves_bash_before_starting_it(self) -> None:
        import ast
        import types

        wanted = {"resolve_shell_command", "capture_command", "run_command"}
        nodes: list[ast.stmt] = [
            node for node in ast.parse(PROOF_TEXT).body
            if isinstance(node, ast.FunctionDef) and node.name in wanted
        ]
        self.assertEqual(len(nodes), len(wanted))
        run = unittest.mock.Mock(return_value=types.SimpleNamespace(returncode=0, stdout="", stderr=""))
        which = unittest.mock.Mock(return_value="C:/Program Files/Git/bin/bash.exe")
        namespace = {
            "ROOT": Path("D:/a/aft/aft"),
            "os": os,
            "sys": sys,
            "shutil": types.SimpleNamespace(which=which),
            "subprocess": types.SimpleNamespace(run=run, PIPE="pipe", STDOUT="stdout"),
        }
        exec(compile(ast.Module(body=nodes, type_ignores=[]), "rust-test-inventory-proof.py", "exec"), namespace)

        namespace["run_command"](["bash", "D:/a/aft/aft/scripts/check-cmake.sh"])
        which.assert_called_once_with("bash")
        self.assertEqual(
            run.call_args.args[0],
            ["C:/Program Files/Git/bin/bash.exe", "D:/a/aft/aft/scripts/check-cmake.sh"],
        )

        which.return_value = None
        with self.assertRaisesRegex(FileNotFoundError, "bash.*PATH"):
            namespace["run_command"](["bash", "scripts/check-cmake.sh"])
        run.assert_called_once()

    def test_systemd_scope_gate_checks_each_owner_and_counts_only_its_parent_harness(self) -> None:
        workflow = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        step = next(
            step for step in workflow["jobs"]["unit-linux-task-scopes"]["steps"]
            if step.get("name") == "Run every user-manager test, with no skips"
        )
        self.assertEqual(step["run"], "bash scripts/check-systemd-task-scopes.sh")
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            cargo = folder / "cargo"
            cargo.write_text('''#!/usr/bin/env bash
set -euo pipefail
if [[ $1 == --version ]]; then echo 'cargo fixture'; exit 0; fi
case "$*" in
  *' -p aft-engine --lib '*) count=1 ;;
  *' -p aft-shell --lib '*) count=22 ;;
  *' -p aft-tools --lib '*) count=1 ;;
  *) echo "unexpected test selection: $*" >&2; exit 9 ;;
esac
if [[ $* == *' -p aft-shell --lib '* && $* != *'--skip bwrap_composition_memory_uses_the_real_task_scope'* ]]; then
  echo 'bubblewrap memory case must be skipped here' >&2; exit 9
fi
if [[ $* == *' --list' ]]; then
  if [[ ${EMPTY_TASK_SCOPE_FIXTURE:-0} == 1 && $* == *' -p aft-tools --lib '* ]]; then count=0; fi
  for ((i=0; i<count; i++)); do printf 'task_scope_case_%s: test\n' "$i"; done
else
  if [[ ${SKIP_LINE_FIXTURE:-0} == 1 && $* == *' -p aft-engine --lib '* ]]; then
    echo 'skipped active composition oracle: AFT_TEST_BWRAP_AFT does not name a built aft binary'
  fi
  if [[ $count == 22 ]]; then
    echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 18 filtered out'
  fi
  printf 'test result: ok. %s passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' "$count"
fi
''')
            cargo.chmod(0o755)
            env = {**os.environ, "PATH": str(folder) + os.pathsep + os.environ["PATH"],
                   "RUNNER_TEMP": str(folder), "EMPTY_TASK_SCOPE_FIXTURE": "0"}
            command = ["bash", "-c", step["run"]]
            result = subprocess.run(command, cwd=REPO_ROOT, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("Systemd task-scope gate passed: 24 tests ran, zero skipped", result.stdout)
            result = subprocess.run(command, cwd=REPO_ROOT, env={**env, "EMPTY_TASK_SCOPE_FIXTURE": "1"},
                                    capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("aft-tools: expected 1 systemd user-manager tests, found 0", result.stderr)
            result = subprocess.run(command, cwd=REPO_ROOT, env={**env, "SKIP_LINE_FIXTURE": "1"},
                                    capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("aft-engine: a selected test skipped its check", result.stderr)

    def test_proof_remaps_every_archive_list_and_partition_to_the_consumer(self) -> None:
        import ast

        calls: list[list[str]] = []
        proof = self._proof_partition_functions(calls)
        consumer = Path("/relocated/consumer-checkout")
        proof["ROOT"] = consumer
        builder = next(
            node for node in ast.walk(ast.parse(PROOF_TEXT))
            if isinstance(node, ast.FunctionDef) and node.name == "archive_command"
        )
        exec(compile(ast.Module(body=[builder], type_ignores=[]), "rust-test-inventory-proof.py", "exec"), proof)
        for bucket, count in (("lib", 5), ("bin", 5), ("integration", 3)):
            command = proof["archive_command"](f"{bucket}.tar.zst")
            calls.append([*command])
            if bucket == "lib":
                command += ["--", "--skip", "platform_verifier_tls_client_subprocess"]
            proof["partition_nextest_entries"](command, [Path(f"{shard}.toml") for shard in range(count)])
        self.assertEqual(len(calls), 16)
        for command in calls:
            with self.subTest(command=command):
                self.assertEqual(command[:3], ["cargo", "nextest", "list"])
                self.assertEqual(command.count("--workspace-remap"), 1)
                remap = command.index("--workspace-remap")
                self.assertEqual(command[remap + 1], str(consumer))
                if "--" in command:
                    self.assertLess(remap, command.index("--"))

    def test_proof_rejects_a_non_positive_partition_count(self) -> None:
        proof = self._proof_partition_functions([])
        for value in ("0", "-2", "three"):
            with self.subTest(value=value):
                with unittest.mock.patch.dict(os.environ, {"AFT_UNIT_PARTITION_COUNT": value}):
                    with self.assertRaises(SystemExit) as raised:
                        proof["unit_partition_count"]()
                self.assertEqual(raised.exception.code, 2)


class TimingOnlyWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(__file__).resolve().parents[2]
        self.suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        self.script = runpy.run_path(str(root / "scripts/ci-timing-tests.py"))

    def test_linux_runs_the_timing_gate_without_enabling_hooks_on_archive_shards(self) -> None:
        job = self.suite["jobs"]["sandbox-landlock-probes"]
        self.assertIn("github.event_name != 'pull_request'", job["if"])
        step = next(
            step for step in job["steps"] if step.get("run") == "python3 scripts/ci-timing-tests.py --check-rest"
        )
        self.assertNotIn("if", step)
        self.assertEqual(self.suite["env"]["AFT_CACHE_FEATURES"], "wasm-grammars,test-hooks")

    def test_only_tests_covered_by_conformance_are_left_out_of_the_diff(self) -> None:
        for suite, constant in (("integration", "CONFORMANCE"), ("rest", "REST_CONFORMANCE")):
            filters = [
                name
                for arguments in re.findall(
                    rf"^\s*gate_cargo test .*--features test-timing-hooks --test {suite} -- (.+)$",
                    GATE_TEXT, re.MULTILINE,
                )
                for name in shlex.split(arguments)
            ]
            self.assertCountEqual(filters, self.script[constant])
        ordinary = "scope::ordinary: test\n"
        with (
            unittest.mock.patch.object(subprocess, "check_output", side_effect=[
                ordinary + "1 test, 0 benchmarks\n",
                ordinary + "scope_revocation::covered: test\n"
                "scope_revocation::ignored_timing_test: test\n"
                "new_module::new_timing_test: test\n4 tests, 0 benchmarks\n",
                "scope_revocation::ignored_timing_test: test\n1 test, 0 benchmarks\n",
            ]) as listing,
            unittest.mock.patch.object(subprocess, "run") as run,
            unittest.mock.patch.dict(os.environ, {"AFT_CI_TARGET_DIR": ""}),
        ):
            run.return_value.stdout = "test result: ok. 2 passed; 0 failed; 0 ignored; 2 filtered out\n"
            self.script["main"]()
        base = ["cargo", "test", "--locked", "-p", "agent-file-tools", "--test", "integration",
                "--features", "wasm-grammars,test-hooks"]
        timing = [*base, "--features", "test-timing-hooks"]
        self.assertEqual(listing.call_args_list[0].args[0], [*base, "--", "--list"])
        self.assertEqual(listing.call_args_list[1].args[0], [*timing, "--", "--list"])
        self.assertEqual(
            run.call_args.args[0],
            [*timing, "--", "--exact", "--include-ignored", "--test-threads=1",
             "new_module::new_timing_test", "scope_revocation::ignored_timing_test"],
        )

    def test_equal_inventories_do_not_report_success(self) -> None:
        ordinary = "scope::ordinary: test\n1 test, 0 benchmarks\n"
        with (
            unittest.mock.patch.object(subprocess, "check_output", return_value=ordinary),
            unittest.mock.patch.object(subprocess, "run") as run,
            self.assertRaisesRegex(ValueError, "did not add any integration tests"),
        ):
            self.script["main"]()
        self.assertEqual(run.call_count, 1, "only the Cargo version probe should execute")

    def test_zero_tests_executed_does_not_report_success(self) -> None:
        ordinary = "scope::ordinary: test\n"
        with (
            unittest.mock.patch.object(subprocess, "check_output", side_effect=[
                ordinary + "1 test, 0 benchmarks\n",
                ordinary + "new_module::new_timing_test: test\n2 tests, 0 benchmarks\n",
                "0 tests, 0 benchmarks\n",
            ]),
            unittest.mock.patch.object(subprocess, "run") as run,
            self.assertRaisesRegex(ValueError, "Expected all 1 timing-only integration tests to pass"),
        ):
            run.return_value.stdout = "test result: ok. 0 passed; 0 failed; 0 ignored; 2 filtered out\n"
            self.script["main"]()

class MacOSUnitWorkflowTests(unittest.TestCase):
    def test_macos_conformance_job_has_room_for_a_cold_build(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        job = suite["jobs"]["unit-macos-conformance"]
        # Preserve the timeout until cold hosted runs measure the full lane.
        self.assertEqual(job["timeout-minutes"], "95")

    def test_libtest_codegen_is_split_without_rebuilding_dependencies(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        job = suite["jobs"]["unit-macos-libtest-archive"]
        self.assertEqual(
            job["env"].get("LIBTEST_CARGO_CONFIG"),
            "profile.test.package.agent-file-tools.codegen-units=256",
        )
        self.assertEqual((suite["env"] | job["env"])["CARGO_INCREMENTAL"], "0")
        self.assertNotIn("CARGO_PROFILE_TEST_CODEGEN_UNITS", job["env"])
        # Leave room for the cold build on the hosted runner.
        self.assertEqual(job["timeout-minutes"], "140")
        cargo_steps = [step["run"] for step in job["steps"] if "run" in step]
        build_steps = [command for command in cargo_steps if re.search(r"\bcargo (nextest|test)\b", command)]
        self.assertEqual(len(build_steps), 2)
        native = suite["jobs"]["unit-macos-native-checks"]
        self.assertNotIn("needs", native)
        self.assertEqual(native["env"]["LIBTEST_CARGO_CONFIG"], job["env"]["LIBTEST_CARGO_CONFIG"])
        probe_steps = [step["run"] for step in native["steps"] if "cargo test " in step.get("run", "")]
        self.assertEqual(len(probe_steps), 2)
        for command in build_steps + probe_steps:
            self.assertIn('--config "$LIBTEST_CARGO_CONFIG"', command)
        audit = next(step for step in native["steps"] if step.get("name") == "Audit native compiler inputs (macOS)")
        self.assertEqual(audit["if"], "matrix.check == 'inputs'")
        lines = audit["run"].splitlines()
        self.assertIsNotNone(ENGINE_SOURCE_AUDIT.fullmatch("\n".join(lines[-4:-2])))
        self.assertEqual(lines[-2:], [
            "python3 crates/aft-engine/checks/github-fixture-copies.py",
            "python3 crates/aft-engine/checks/shell-fixture-copies.py",
        ])
        self.assertNotIn("CARGO_TARGET_DIR", audit.get("env", {}))
        archive = next(command for command in build_steps if "nextest archive" in command)
        self.assertIn("--timings", archive)
        self.assertIn('/usr/bin/time -l cargo nextest archive', archive)
        upload = next(step for step in job["steps"] if step.get("with", {}).get("name") == "macos-libtest-archive")
        paths = upload["with"]["path"].splitlines()
        self.assertTrue(all(path.startswith("${{ env.AFT_CI_ARCHIVE_DIR }}/") for path in paths))
        # Timings survive a failure in any step after the archive build.
        timings = next(step for step in job["steps"] if step.get("with", {}).get("name") == "macos-libtest-timings")
        self.assertIn("always()", timings["if"])
        self.assertEqual(timings["with"]["path"], "target/cargo-timings/")
        steps = job["steps"]
        archive_index = next(i for i, step in enumerate(steps) if "nextest archive" in step.get("run", ""))
        self.assertEqual(steps.index(timings), archive_index + 1)

    def test_macos_tests_run_hosted_without_mac_mini_holds(self) -> None:
        suite = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_unit-suite.yml"))
        e2e = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_e2e-suite.yml"))
        tests = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        acceptance_path = ".github/workflows/sandbox-acceptance.yml"
        acceptance = workflow_gates.parse_workflow(str(REPO_ROOT / acceptance_path))
        caller = tests["jobs"]["sandbox-acceptance"]
        self.assertEqual(caller["uses"], f"./{acceptance_path}")
        self.assertEqual(workflow_gates.landing_condition(caller["if"]), "${{ github.event_name != 'pull_request' }}")
        self.assertEqual(acceptance["jobs"]["macos"]["runs-on"], "macos-26")
        self.assertNotIn("if", acceptance["jobs"]["macos"])
        jobs = suite["jobs"]
        hosted = {name: jobs[name] for name in jobs["unit-macos"]["needs"]}
        hosted["e2e-macos"] = e2e["jobs"]["e2e-macos"]
        for name, job in hosted.items():
            with self.subTest(job=name):
                self.assertEqual(job["runs-on"], "macos-26")
                self.assertEqual(job["env"]["CARGO_BUILD_JOBS"], "2")
                self.assertNotIn("AFT_CI_TARGET_DIR", str(job))
                self.assertNotIn("steps.macos-hold", str(job))
        for workflow in (tests, suite, e2e, acceptance):
            for name, job in workflow["jobs"].items():
                with self.subTest(job=name):
                    self.assertNotIn("mac-mini", str(job.get("runs-on", "")))
                    self.assertNotIn("mac-mini", str(job.get("strategy", {})))
                    self.assertNotIn("./.github/actions/macos-hold", [step.get("uses") for step in job.get("steps", [])])
        self.assertFalse(any("blacksmith" in str(job.get("runs-on", "")).lower() for job in jobs.values()))

        producer = jobs["unit-macos-libtest-archive"]
        self.assertEqual(producer["name"], "Cargo libtest archive (macOS)")
        shards = jobs["unit-macos-libtest-shard"]
        self.assertEqual(shards["name"], "Cargo libtest shard ${{ matrix.shard }}/8 (macOS)")
        self.assertEqual(shards["strategy"]["matrix"]["shard"], [str(shard) for shard in range(1, 9)])
        for job in (producer, shards):
            self.assertIn("github.event_name", job["if"])
            self.assertNotIn("github.ref", job["if"])

    def test_release_builds_and_nightly_cost_gate_stay_on_the_mac_mini(self) -> None:
        release = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/release.yml"))
        macos = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_release-macos.yml"))
        cost = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/cost-gate.yml"))
        for arch, name in (("arm64", "Build macOS ARM64"), ("x64", "Build macOS x64")):
            job = macos["jobs"][f"build-darwin-{arch}"]
            self.assertEqual(job["name"], name)
            self.assertEqual(job["runs-on"], ["self-hosted", "mac-mini"], name)
        self.assertEqual(release["jobs"]["e2e-darwin-arm64"]["runs-on"], "macos-26")
        self.assertEqual(cost["jobs"]["cost-gate"]["runs-on"], ["self-hosted", "mac-mini"])
        self.assertEqual(set(cost["on"]), {"schedule", "workflow_dispatch"})
        self.assertFalse(any("blacksmith" in str(job.get("runs-on", "")).lower() for job in release["jobs"].values()))

    def test_macos_libtest_timing_summaries_survive_success_and_failure(self) -> None:
        suite = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_unit-suite.yml"))
        for job_id, invocation, heading, runner in (
            ("unit-macos-libtest-archive", "/usr/bin/time -l cargo nextest archive", "Build duration", "macos-26"),
            ("unit-macos-libtest-shard", "./scripts/rust-test-gate.sh", "Test duration", "macos-26"),
        ):
            step = next(step for step in suite["jobs"][job_id]["steps"] if invocation in step.get("run", ""))
            self.assertEqual(step["shell"], "bash")
            prelude = step["run"].split(invocation)[0]
            for status in (0, 23):
                with self.subTest(job=job_id, status=status), tempfile.TemporaryDirectory() as tmp:
                    summary = Path(tmp) / "summary.md"
                    result = subprocess.run(
                        ["bash", "-e", "-o", "pipefail", "-c", prelude + f"exit {status}\n"],
                        env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary), "RUNNER_NAME": "test-runner", "AFT_NEXTEST_PARTITION": "time:2/8"},
                        capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, status, result.stderr)
                    text = summary.read_text()
                    self.assertIn(f"Runner: {runner} (test-runner)", text)
                    self.assertRegex(text, rf"{heading}: \d+s")

    def test_mac_mini_release_builds_hold_through_cleanup_and_fit_post_grant_lease(self) -> None:
        work_budgets = {
            "build-darwin-arm64": 150,
            "build-darwin-x64": 150,
        }
        hold_script = runpy.run_path(str(REPO_ROOT / "scripts/ci/macos-hold.py"))
        wait_minutes = hold_script["GRANT_WAIT"].total_seconds() / 60
        renewal_minutes = hold_script["RENEWAL_ACK_WAIT"].total_seconds() / 60
        lease_minutes = hold_script["protocol"].MAX_HOLD_DURATION.total_seconds() / 60
        cleanup_margin_minutes = 5  # GitHub's cancellation grace period
        self.assertLessEqual(lease_minutes, 180)

        jobs = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_release-macos.yml"))["jobs"]
        held_jobs = {name: job for name, job in jobs.items() if job.get("runs-on") == ["self-hosted", "mac-mini"]}
        self.assertEqual(held_jobs.keys(), work_budgets.keys())

        for name, job in held_jobs.items():
            with self.subTest(job=name):
                steps = job["steps"]
                self.assertEqual(len(steps), 6)
                self.assertEqual(steps[0], {"uses": "actions/checkout@v5", "id": "checkout"})
                self.assertEqual(steps[1], {
                    "uses": "./.github/actions/native-ci-state",
                    "id": "python-preflight",
                    "with": {"phase": "python"},
                })
                acquire, release = steps[2], steps[-1]
                for step in (acquire, release):
                    self.assertEqual(step["uses"], "./.github/actions/macos-hold")
                self.assertEqual(acquire["with"], {"phase": "acquire", "release-window": "true"})
                self.assertEqual(acquire["id"], "hold")
                self.assertEqual(job["outputs"]["hold_granted"], "${{ steps.hold.outputs.granted }}")
                self.assertEqual(release["with"], {"phase": "release"})
                self.assertNotIn("if", acquire)
                self.assertEqual(release["if"], "always() && steps.python-preflight.outcome == 'success'")
                work_budget = work_budgets[name]
                # The disk is freed while the machine is still held.
                free = steps[4]
                self.assertEqual(free["if"], "always()")
                free_budget = int(free["timeout-minutes"])
                self.assertGreaterEqual(int(job["timeout-minutes"]), work_budget + free_budget + wait_minutes)
                self.assertLessEqual(
                    renewal_minutes + work_budget + free_budget + cleanup_margin_minutes, lease_minutes)
                # An early grant can leave nearly the whole job timeout.
                # All release work must be inside a separately timed step.
                arch = name.removeprefix("build-darwin-")
                self.assertEqual(steps[3]["uses"], f"./.github/actions/release-darwin-{arch}")
                self.assertEqual(steps[3]["if"], "steps.hold.outputs.granted == 'true'")
                self.assertEqual(int(steps[3]["timeout-minutes"]), work_budget)

    def test_unit_archive_compilation_isolated_and_real_cli_is_retained(self) -> None:
        lib = workflow_job("unit-macos-libtest-archive")
        binary = workflow_job("unit-macos-bin-archive")
        self.assertIn("--workspace --lib --test sandbox_launch_probe", lib)
        self.assertIn("--workspace --bins --test sandbox_launch_probe", binary)
        self.assertIn("-E 'kind(lib)'", lib)
        self.assertIn("-E 'kind(bin)'", binary)

    def test_required_macos_check_aggregates_every_lane(self) -> None:
        summary = workflow_job("unit-macos")
        expected_lanes = {
            "unit-macos-nextest-archive",
            "unit-macos-libtest-archive",
            "unit-macos-bin-archive",
            "unit-macos-inventory-proof",
            "unit-macos-native-checks",
            "unit-macos-libtest-shard",
            "unit-macos-nextest",
            "unit-macos-nextest-2",
            "unit-macos-nextest-3",
            "unit-macos-watcher",
            "unit-macos-conformance",
        }

        self.assertIn("name: Unit tests (macOS)", summary)
        self.assertIn("if: ${{ always() && !inputs.windows_arm64_only && github.event_name != 'pull_request' "
                      "&& !inputs.reuse_train }}", summary)
        for lane in expected_lanes:
            self.assertIn(f"- {lane}", summary)
            self.assertIn(f"needs.{lane}.result", summary)
        self.assertIn('if [[ "$result" != "success" ]]', summary)
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        aggregate = suite["jobs"]["unit-macos"]["steps"][0]
        loop = re.search(r"for lane in (.*); do", aggregate["run"])
        self.assertIsNotNone(loop)
        self.assertEqual(
            set(loop.group(1).split()),
            {key.removesuffix("_RESULT") for key in aggregate["env"]},
        )

    def test_macos_rust_buckets_and_bun_suite_keep_separate_coverage(self) -> None:
        integration_archive = workflow_job("unit-macos-nextest-archive")
        self.assertIn("scripts/ci-macos-integration-archive.py archive", integration_archive)
        self.assertIn("scripts/ci-macos-integration-archive.py list", integration_archive)
        self.assertIn("macos-integration-inventory.json", integration_archive)
        self.assertIn("macos-doctest-inventory.txt", integration_archive)

        libtest_archive = workflow_job("unit-macos-libtest-archive")
        self.assertIn("kind(lib)", libtest_archive)
        self.assertNotIn("kind(bin)", libtest_archive)
        self.assertIn("macos-libtest-inventory.json", libtest_archive)

        bin_archive = workflow_job("unit-macos-bin-archive")
        self.assertIn("kind(bin)", bin_archive)
        self.assertIn("macos-bin-inventory.json", bin_archive)

        inventory = workflow_job("unit-macos-inventory-proof")
        self.assertIn("AFT_NEXTEST_ARCHIVE_LIB_FILE", inventory)
        self.assertIn("AFT_NEXTEST_ARCHIVE_BIN_FILE", inventory)
        self.assertIn("AFT_NEXTEST_ARCHIVE_INTEGRATION_FILE", inventory)
        self.assertIn("AFT_NEXTEST_SOURCE_INVENTORY_LIB_FILE", inventory)
        self.assertIn("AFT_NEXTEST_SOURCE_INVENTORY_BIN_FILE", inventory)
        self.assertIn("AFT_NEXTEST_SOURCE_INVENTORY_INTEGRATION_FILE", inventory)
        self.assertIn("AFT_WATCHER_TEST_INVENTORY_FILE", inventory)
        self.assertIn("scripts/rust-test-inventory-proof.py", inventory)

        libtest = workflow_job("unit-macos-libtest-shard")
        self.assertIn("unit-macos-libtest-archive", libtest)
        self.assertIn("unit-macos-bin-archive", libtest)
        self.assertIn("macos-libtest-archive", libtest)
        self.assertIn("macos-bin-archive", libtest)
        self.assertIn("max-parallel: 8", libtest)
        self.assertIn("AFT_NEXTEST_ARCHIVE_BIN_FILE", libtest)
        self.assertIn("AFT_GATE_PHASES: ${{ matrix.shard == 1 && 'lib,lib-shard' || 'lib-shard' }}", libtest)
        self.assertIn("AFT_NEXTEST_PARTITION: time:${{ matrix.shard }}/8", libtest)
        self.assertIn("AFT_NEXTEST_EXTRACT_TO: ${{ github.workspace }}", libtest)

        integration = workflow_job("unit-macos-nextest")
        self.assertIn("./.github/actions/integration-shard", integration)
        self.assertIn("platform: macos", integration)
        self.assertIn('shard: "1"', integration)

        watcher = workflow_job("unit-macos-watcher")
        self.assertIn("AFT_GATE_PHASES: watcher", watcher)

        conformance = workflow_job("unit-macos-conformance")
        self.assertIn("AFT_GATE_PHASES: conformance", conformance)
        self.assertIn("bun run test:unit", conformance)

    def test_timing_only_integration_reuses_the_macos_conformance_build(self) -> None:
        root = Path(__file__).resolve().parents[2]
        suite = workflow_gates.parse_workflow(str(root / ".github/workflows/_unit-suite.yml"))
        watcher_steps = suite["jobs"]["unit-macos-watcher"]["steps"]
        self.assertFalse(any(
            "scripts/ci-timing-tests.py" in step.get("run", "")
            for step in watcher_steps
        ))

        conformance_steps = suite["jobs"]["unit-macos-conformance"]["steps"]
        gate_index = next(
            index for index, step in enumerate(conformance_steps)
            if "./scripts/rust-test-gate.sh" in step.get("run", "").splitlines()
            and step.get("env", {}).get("AFT_GATE_PHASES") == "conformance"
        )
        timing_index = next(
            index for index, step in enumerate(conformance_steps)
            if "scripts/ci-timing-tests.py" in step.get("run", "")
        )
        self.assertLess(gate_index, timing_index)
        self.assertNotIn("if", conformance_steps[timing_index])

    def test_macos_libtest_archives_are_prewarmed_before_keychain_test(self) -> None:
        prewarm_start = GATE_TEXT.index("if phase_enabled lib-shard")
        prewarm = GATE_TEXT.index("extract nextest archive for macOS libtest prewarming")
        warm = GATE_TEXT.index("./scripts/warm-macos-nextest-archive.sh", prewarm_start)
        keychain = GATE_TEXT.index("if phase_enabled lib; then")

        self.assertLess(prewarm_start, prewarm)
        self.assertLess(prewarm, keychain)
        self.assertLess(warm, keychain)
        self.assertIn("extract_nextest_archive_for_prewarm", GATE_TEXT[prewarm_start:keychain])
        self.assertIn("AFT_NEXTEST_ARCHIVE_BIN_FILE", GATE_TEXT[prewarm_start:keychain])
        extract_helper = GATE_TEXT[GATE_TEXT.index("extract_nextest_archive_for_prewarm() {"):prewarm_start]
        self.assertLess(extract_helper.index('df -h "$extract_to"'), extract_helper.index("cargo nextest list"))

    def test_macos_libtest_downloads_verify_before_extract(self) -> None:
        suite = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/_unit-suite.yml"))
        for job in ("unit-macos-libtest-shard", "unit-macos-inventory-proof"):
            steps = suite["jobs"][job]["steps"]
            consumer = next(index for index, step in enumerate(steps) if any(command in step.get("run", "") for command in (
                "./scripts/rust-test-gate.sh", "python3 scripts/rust-test-inventory-proof.py",
            )))
            for artifact, archive in (("macos-libtest-archive", "macos-libtest-nextest.tar.zst"),
                                      ("macos-bin-archive", "macos-bin-nextest.tar.zst")):
                download = next(step for step in steps if step.get("with", {}).get("name") == artifact)
                with self.subTest(job=job, artifact=artifact):
                    self.assertEqual(download["uses"], DOWNLOAD_RETRY)
                    self.assertEqual(download["with"].get("verify-zstd"), archive)
                    self.assertNotIn("continue-on-error", download)
                    self.assertLess(steps.index(download), consumer)

    def test_macos_backtrace_probe_runs_once_with_local_objects_outside_archive_and_shards(self) -> None:
        probe = "cargo test --features wasm-grammars -p agent-file-tools -p aft-base -p aft-db --features test-hooks --lib panic_hook_preserves_default_backtrace_behavior_and_persists"
        archive = workflow_job("unit-macos-libtest-archive")
        shard = workflow_job("unit-macos-libtest-shard")

        native = workflow_job("unit-macos-native-checks")
        self.assertEqual(native.count(probe), 1)
        self.assertIn("if: matrix.check == 'backtrace'", native)
        self.assertNotIn(probe, archive)
        self.assertNotIn(probe, shard)
        self.assertIn(probe, GATE_TEXT)
        self.assertIn('"$(uname)" != "Darwin"', GATE_TEXT)
        self.assertNotIn(
            "cargo nextest run --archive-file $AFT_NEXTEST_ARCHIVE_FILE -E kind(lib) panic_hook_preserves_default_backtrace_behavior_and_persists",
            GATE_TEXT,
        )
        self.assertIn(
            "serial_backtrace_candidates",
            PROOF_TEXT,
        )
        self.assertIn("serial_tests_in_unit_partitions", PROOF_TEXT)
        self.assertIn("Serial-probe inventory:", PROOF_TEXT)

    def test_macos_inventory_proof_checks_source_archives_and_partitions(self) -> None:
        inventory = workflow_job("unit-macos-inventory-proof")
        for variable in (
            "AFT_NEXTEST_ARCHIVE_LIB_FILE",
            "AFT_NEXTEST_ARCHIVE_BIN_FILE",
            "AFT_NEXTEST_ARCHIVE_INTEGRATION_FILE",
            "AFT_NEXTEST_SOURCE_INVENTORY_LIB_FILE",
            "AFT_NEXTEST_SOURCE_INVENTORY_BIN_FILE",
            "AFT_NEXTEST_SOURCE_INVENTORY_INTEGRATION_FILE",
            "AFT_WATCHER_TEST_INVENTORY_FILE",
            "AFT_DOCTEST_INVENTORY_FILE",
        ):
            self.assertIn(variable, inventory)
        self.assertIn("AFT_NEXTEST_ARCHIVE_LIB_FILE", inventory)
        self.assertIn("AFT_NEXTEST_ARCHIVE_BIN_FILE", inventory)
        self.assertIn('"lib": partition_coverage_errors(lib_entries, [lib_archive_entries])', PROOF_TEXT)
        self.assertIn('"bin": partition_coverage_errors(bin_entries, [bin_archive_entries])', PROOF_TEXT)
        self.assertIn('lib_partitions = partition_nextest_entries(lib_command, unit_configs, {"lib"})', PROOF_TEXT)
        self.assertIn('bin_partitions = partition_nextest_entries(bin_command, unit_configs, {"bin"})', PROOF_TEXT)
        self.assertIn("any(unexpected_archives.values())", PROOF_TEXT)
        self.assertIn("or any(source_archive_errors)", PROOF_TEXT)
        self.assertIn("any(partition_errors)", PROOF_TEXT)
        self.assertIn("unit_partition_errors = partition_coverage_errors(", PROOF_TEXT)
        self.assertIn("unit_shardable_entries, unit_partitions", PROOF_TEXT)
        self.assertIn("integration_partition_errors = partition_coverage_errors(", PROOF_TEXT)
        self.assertIn("integration_shardable_entries, integration_partitions", PROOF_TEXT)

    def test_macos_conformance_starts_with_its_own_build_not_archive_artifacts(self) -> None:
        conformance = workflow_job("unit-macos-conformance")
        dependencies = conformance.split("    steps:", 1)[0]

        self.assertNotIn("needs:", dependencies)
        self.assertNotIn("actions/download-artifact", conformance)
        self.assertIn("python3 scripts/check-path-deps.py", conformance)
        self.assertIn("cargo rustc --features wasm-grammars -p agent-file-tools", conformance)
        self.assertIn("AFT_BINARY_PATH: ${{ env.AFT_CI_JOB_DIR }}/aft", conformance)


class StageAftTests(unittest.TestCase):
    def setUp(self) -> None:
        self.stage = runpy.run_path(str(REPO_ROOT / "scripts/ci-stage-aft.py"))

    def test_stages_the_executable_and_pdb_from_a_fresh_cargo_artifact(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp).resolve()
            target = job / "cargo-target"
            output = target / "unexpected profile directory"
            output.mkdir(parents=True)
            executable = output / "aft.exe"
            executable.write_bytes(b"right executable")
            pdb = output / "aft.pdb"
            pdb.write_bytes(b"matching symbols")
            (target / "aft.exe").write_bytes(b"wrong executable")
            line = json.dumps({"reason": "compiler-artifact", "target": {"name": "aft", "kind": ["bin"]},
                               "fresh": True, "executable": str(executable),
                               "filenames": [str(executable), str(pdb)]})
            artifact = self.stage["read_aft_artifact"]([line])
            self.stage["stage_artifact"](artifact, target, job, True)
            self.assertEqual((job / "aft.exe").read_bytes(), b"right executable")
            self.assertEqual((job / "aft.pdb").read_bytes(), b"matching symbols")
            (job / "aft.exe").write_bytes(b"signed copy")
            self.assertEqual(executable.read_bytes(), b"right executable")

    def test_refuses_to_stage_when_cargo_reports_no_aft_executable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp).resolve()
            target = job / "cargo-target"
            target.mkdir()
            (target / "aft").write_bytes(b"stale executable")
            stream = [json.dumps({"reason": "compiler-artifact", "target": {"name": "aft", "kind": ["bin"]},
                                  "fresh": True, "executable": None, "filenames": []}),
                      json.dumps({"reason": "build-finished", "success": True})]
            artifact = self.stage["read_aft_artifact"](stream)
            with self.assertRaisesRegex(ValueError, "Cargo did not report an executable for the aft binary"):
                self.stage["stage_artifact"](artifact, target, job, False)
            self.assertFalse((job / "aft").exists())

    def test_refuses_an_executable_from_the_shared_target(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            shared = root / "shared-target"
            shared.mkdir()
            executable = shared / "aft"
            executable.touch()
            job = root / "job"
            job.mkdir()
            with self.assertRaisesRegex(ValueError, "unexpected aft executable"):
                self.stage["stage_artifact"]({"executable": str(executable)}, job / "cargo-target", job, False)
            self.assertFalse((job / "aft").exists())

    def test_legacy_msvc_invalidation_removes_only_the_profile_binary_and_pdb(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            build = Path(tmp).resolve()
            profile = Path("x86_64-pc-windows-msvc/stage")
            removed = [profile / "deps" / file for file in ("aft.exe", "aft.pdb")]
            kept = [profile / "aft.exe", profile / "deps/libaft.rlib",
                    Path("aarch64-pc-windows-msvc/stage/deps/aft.exe")]
            for path in removed + kept:
                (build / path).parent.mkdir(parents=True, exist_ok=True)
                (build / path).touch()
            self.stage["invalidate_legacy_msvc_binary"](build, profile)
            self.assertTrue(all(not (build / path).exists() for path in removed))
            self.assertTrue(all((build / path).is_file() for path in kept))


class NativeSelfHostedWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.suites = [workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows" / filename))
                       for filename in ("_unit-suite.yml", "_e2e-suite.yml")]
        spec = importlib.util.spec_from_file_location("native_ci_state", REPO_ROOT / "scripts/ci-native-state.py")
        assert spec is not None and spec.loader is not None
        self.state = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.state)

    def test_line_ending_drift_picks_only_pinned_files_whose_bytes_differ(self) -> None:
        listing = b"\0".join([
            b"i/lf    w/crlf  attr/-text          \tvectors/a.json",
            b"i/lf    w/crlf  attr/text eol=lf    \tlf/b.txt",
            b"i/lf    w/crlf  attr/               \tplain/autocrlf.rs",
            b"i/lf    w/lf    attr/-text          \tvectors/clean.json",
            b"i/-text w/-text attr/-text          \tbinary/blob.bin",
            b"i/lf    w/      attr/-text          \tmissing/gone.json",
            b"",
        ])
        self.assertEqual(self.state.stale_line_ending_paths(listing), [b"vectors/a.json", b"lf/b.txt"])

    def test_line_ending_drift_rewrites_a_file_left_converted_by_an_older_rule(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git = lambda *args: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", *args],
                                               cwd=repo, check=True, capture_output=True)
            git("init", "-q")
            git("config", "core.autocrlf", "true")
            (repo / "vectors").mkdir()
            (repo / "vectors/a.json").write_bytes(b'{"a": 1}\n{"b": 2}\n')
            git("add", ".")
            git("commit", "-qm", "vectors")
            # Reproduce a Windows checkout made before the file was pinned.
            (repo / "vectors/a.json").unlink()
            git("checkout", "--", "vectors/a.json")
            self.assertIn(b"\r\n", (repo / "vectors/a.json").read_bytes())
            # An old, stat-clean file: git trusts its cached stat and never
            # re-reads it, as on a runner that checked it out runs ago.
            os.utime(repo / "vectors/a.json", (1_600_000_000, 1_600_000_000))
            git("update-index", "--refresh")
            (repo / ".gitattributes").write_text("vectors/** -text\n")
            git("add", ".gitattributes")
            git("commit", "-qm", "pin vectors")
            git("checkout", "--force", "HEAD")
            self.assertIn(b"\r\n", (repo / "vectors/a.json").read_bytes(), "git keeps the stale bytes")
            self.state.refresh_line_ending_drift(repo)
            self.assertEqual((repo / "vectors/a.json").read_bytes(), b'{"a": 1}\n{"b": 2}\n')

    def native_jobs(self):
        return [(name, job) for suite in self.suites for name, job in suite["jobs"].items()
                 if job.get("runs-on") in ("macos-26", "windows-2025", WINDOWS_UNIT_RUNNER)]

    def test_required_native_check_names_are_unchanged(self) -> None:
        names = {f"{prefix} / {job['name']}" for prefix, suite in zip(("Unit", "E2E"), self.suites)
                 for job in suite["jobs"].values()}
        tests = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        names.update(job["name"] for job in tests["jobs"].values())
        required = {
            "Unit / Unit tests (macOS)", "Unit / Cargo test archive (macOS)",
            "E2E / E2E (macOS native)", "Unit / Bash permission e2e (Windows)",
            "Unit / Cargo check deny-warnings (Windows)", "Unit / Cargo libtest + watcher (Windows)",
            "Unit / Cargo test archive (Windows)", "E2E / E2E (Windows native)",
        }
        required.update(f"Unit / Cargo integration shard {shard}/3 ({platform})"
                        for platform in ("macOS", "Windows") for shard in (1, 2, 3))
        self.assertEqual(required - names, set())

    def test_native_e2e_uses_the_job_local_binary(self) -> None:
        jobs = {**self.suites[0]["jobs"], **self.suites[1]["jobs"]}
        for job, binary, command in (
            ("unit-windows-bash", "aft.exe", "bun test src/__tests__/e2e/bash.test.ts"),
            ("unit-macos-conformance", "aft", "bun run test:unit"),
            ("e2e-windows", "aft.exe", "tests/windows-e2e/run.ps1"),
            ("e2e-macos", "aft", "tests/macos-e2e/run.sh"),
        ):
            with self.subTest(job=job):
                paths = [step.get("env", {}).get("AFT_BINARY_PATH") for step in jobs[job]["steps"]
                         if command in step.get("run", "")]
                self.assertEqual(paths, [f"${{{{ env.AFT_CI_JOB_DIR }}}}/{binary}"])

    def test_windows_native_e2e_allows_a_cold_build(self) -> None:
        job = self.suites[1]["jobs"]["e2e-windows"]
        self.assertEqual(int(job["timeout-minutes"]), 60)

    def test_hosted_native_jobs_prepare_job_local_state_without_machine_cleanup(self) -> None:
        jobs = self.native_jobs()
        self.assertEqual(len(jobs), 23)
        for name, job in jobs:
            with self.subTest(job=name):
                steps = job["steps"]
                python = {"uses": "actions/setup-python@v6", "with": {"python-version": "3.14"}}
                self.assertEqual(steps[1], python)
                expected = WINDOWS_UNIT_NATIVE_STATE_SETUP if job["runs-on"] == WINDOWS_UNIT_RUNNER else NATIVE_STATE_SETUP
                self.assertEqual(steps[2], expected)
                self.assertFalse(any(
                    step.get("with", {}).get("phase") == "cleanup"
                    for step in steps if step.get("uses") == "./.github/actions/native-ci-state"
                ))
                env = job.get("env", {})
                self.assertNotIn("CARGO_TARGET_DIR", env)
                self.assertNotIn("CARGO_BUILD_TARGET_DIR", env)

    def test_any_self_hosted_test_job_avoids_github_cache_and_artifacts(self) -> None:
        def check(steps, owner):
            for step in steps:
                action = step.get("uses", "")
                # A hosted-only composite gates every nested transfer as well.
                if "runner.environment == 'github-hosted'" in step.get("if", ""):
                    continue
                if action in ("oven-sh/setup-bun@v2", "./.github/actions/setup-bun"):
                    no_cache = step["with"].get("no-cache", "")
                    if no_cache == SOAK_BUN_CACHE:
                        # Pass-through inside the retry wrapper: the wrapper's
                        # own inputs are checked where the wrapper is used.
                        continue
                    self.assertIn(no_cache, ("true", "${{ runner.environment == 'self-hosted' || env.AFT_CI_CACHE_READ_ONLY == 'true' }}"))
                if action == "actions/setup-node@v5":
                    self.assertIn(step["with"]["package-manager-cache"], (
                        "false", "${{ runner.environment == 'github-hosted' && env.AFT_CI_CACHE_READ_ONLY != 'true' }}",
                    ))
                if action == "actions/setup-python@v6":
                    self.assertNotIn("cache", step.get("with", {}))
                self.assertFalse(any(service in action for service in (
                    "actions/cache", "deps-cache-restore", "upload-artifact", "download-artifact",
                )), f"{owner}: ungated remote transfer {action}")
                if action.startswith("./.github/actions/"):
                    composite = workflow_gates.parse_workflow(str(REPO_ROOT / action / "action.yml"))
                    check(composite["runs"]["steps"], action)
        checked = 0
        for suite in self.suites:
            for name, job in suite["jobs"].items():
                if "self-hosted" in job.get("runs-on", []):
                    check(job["steps"], name)
                    checked += 1
        self.assertEqual(checked, 0)

    def test_native_jobs_prepare_host_tools_and_rust_components_before_use(self) -> None:
        shard = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/integration-shard/action.yml"))
        rust_action = "dtolnay/rust-toolchain@1.100.1"
        windows_rust = "./.github/actions/windows-unit-rust"
        windows_setup = workflow_gates.parse_workflow(str(REPO_ROOT / windows_rust / "action.yml"))
        for name, job in self.native_jobs():
            with self.subTest(job=name):
                steps = job["steps"]
                self.assertEqual(steps[3]["uses"], "./.github/actions/setup-bun")
                self.assertEqual(steps[4]["uses"], "actions/setup-node@v5")
                rust = [step for step in steps if step.get("uses") in (rust_action, windows_rust)]
                if not rust:
                    platform = next(step["with"]["platform"] for step in steps
                                    if step.get("uses") == "./.github/actions/integration-shard")
                    rust = [step for step in shard["runs"]["steps"]
                            if step.get("uses") in (rust_action, windows_rust)
                            and step.get("if", "").startswith(f"inputs.platform == '{platform}'")]
                self.assertEqual(len(rust), 1)
                setup = windows_setup["runs"]["steps"][0] if rust[0]["uses"] == windows_rust else rust[0]
                self.assertEqual(set(setup["with"]["components"].split(", ")),
                                 {"rustfmt", "clippy", "rust-analyzer"})
                if rust[0] in steps:
                    first_use = next((i for i, step in enumerate(steps)
                                      if re.search(r"\bcargo\b|scripts/check-path-deps.py", step.get("run", ""))), len(steps))
                    self.assertLess(steps.index(rust[0]), first_use)
        conformance = self.suites[0]["jobs"]["unit-macos-conformance"]["steps"]
        gh = next(step for step in conformance if step.get("name") == "Install GitHub CLI for pinned helper downloads")
        fetch = next(step for step in conformance if step.get("name") == "Fetch pinned subc-core")
        self.assertNotIn("brew", gh["run"])
        self.assertLess(conformance.index(gh), conformance.index(fetch))

    def test_macos_gh_install_checks_the_version_and_zip_digest_before_use(self) -> None:
        conformance = self.suites[0]["jobs"]["unit-macos-conformance"]["steps"]
        step = next(step for step in conformance if step.get("name") == "Install GitHub CLI for pinned helper downloads")
        script = step["run"]
        version = re.search(r"(?m)^gh_version=([\d.]+)$", script)
        pin = re.search(r"(?m)^gh_sha256=([0-9a-f]{64})$", script)
        assert version is not None and pin is not None, "expected a pinned GitHub CLI release and checksum"
        version = version[1]
        dist = f"gh_{version}_macOS_arm64"
        url = f"https://github.com/cli/cli/releases/download/v{version}/{dist}.zip"
        test_binary = f"#!/bin/sh\necho 'gh version {version} (fixture)'\n"
        cases = ((version, False, True), (None, True, True), (version + "0", True, True), (None, False, False))
        for installed, matching_hash, success in cases:
            with self.subTest(installed=installed, matching_hash=matching_hash), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                job = root / "job folder"
                job.mkdir()
                tools = root / "tools"
                tools.mkdir()
                for command in ("mktemp", "shasum", "unzip", "rm"):
                    path = shutil.which(command)
                    assert path is not None, f"{command} is required for the offline installer contract test"
                    (tools / command).symlink_to(path)
                curl = tools / "curl"
                curl.write_text('''#!/bin/bash
set -euo pipefail
printf '%s\\n' "${!#}" > "$DOWNLOAD_LOG"
while [[ "$1" != --output ]]; do shift; done
/bin/cp "$ZIP_FIXTURE" "$2"
''')
                curl.chmod(0o755)
                if installed is not None:
                    gh = tools / "gh"
                    gh.write_text(f"#!/bin/sh\necho 'gh version {installed} (existing)'\n")
                    gh.chmod(0o755)
                fixture = root / "offline.zip"
                with zipfile.ZipFile(fixture, "w") as archive:
                    entry = zipfile.ZipInfo(f"{dist}/bin/gh")
                    entry.create_system = 3  # Preserve the Unix executable bit when unzipping.
                    entry.external_attr = 0o100755 << 16
                    archive.writestr(entry, test_binary)
                fixture_hash = hashlib.sha256(fixture.read_bytes()).hexdigest()
                path_file = root / "github-path"
                path_file.touch()
                log = root / "download-url"
                result = subprocess.run(
                    ["/bin/bash", "-c", script.replace(pin[1], fixture_hash) if matching_hash else script],
                    env={**os.environ, "PATH": str(tools), "AFT_CI_JOB_DIR": str(job), "GITHUB_PATH": str(path_file),
                         "ZIP_FIXTURE": str(fixture), "DOWNLOAD_LOG": str(log)},
                    capture_output=True, text=True,
                )
                self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
                if installed == version:
                    self.assertFalse(log.exists(), "already pinned; no download should occur")
                    self.assertEqual(path_file.read_text(), "")
                else:
                    self.assertEqual(log.read_text().strip(), url)
                    if success:
                        installed_bin = Path(path_file.read_text().strip())
                        self.assertTrue(installed_bin.is_relative_to(job))
                        self.assertEqual((installed_bin / "gh").read_text(), test_binary)
                        self.assertIn(f"gh version {version} (fixture)", result.stdout)
                        self.assertFalse(list(job.glob("*/*.zip")), "remove the downloaded zip after installation")
                    else:
                        self.assertIn("checksum did NOT match", result.stderr)
                        self.assertEqual(path_file.read_text(), "")
                        self.assertFalse(list(job.glob("*/*/bin/gh")), "do not unpack an unverified zip")

    def test_local_archive_consumers_keep_run_scoped_paths(self) -> None:
        for name, job in self.native_jobs():
            for step in job["steps"]:
                for key, value in step.get("env", {}).items():
                    if ("ARCHIVE" in key or "INVENTORY" in key) and key != "AFT_PROOF_STAMP_ARCHIVE":
                        self.assertTrue(value.startswith("${{ env.AFT_CI_ARCHIVE_DIR }}/"), (name, key, value))
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/integration-shard/action.yml"))
        for step in action["runs"]["steps"]:
            if "AFT_NEXTEST_ARCHIVE_FILE" in step.get("env", {}):
                self.assertIn("env.AFT_CI_ARCHIVE_DIR || runner.temp", step["env"]["AFT_NEXTEST_ARCHIVE_FILE"])

    def test_native_test_steps_do_not_inherit_cargo_target_overrides(self) -> None:
        checked = 0
        for name, job in self.native_jobs():
            for step in job["steps"]:
                run = step.get("run", "")
                env = step.get("env", {})
                if "CARGO_TARGET_DIR" in env:
                    if "scripts/ci-stage-aft.py" in run:
                        self.assertEqual(env["CARGO_TARGET_DIR"], "${{ env.AFT_CI_JOB_DIR }}/cargo-target", name)
                        self.assertEqual(env["CARGO_BUILD_BUILD_DIR"], "${{ github.workspace }}/target", name)
                        self.assertNotIn("--legacy-msvc-profile-dir", run, name)
                    else:
                        self.assertEqual(env["CARGO_TARGET_DIR"], "${{ env.AFT_CI_TARGET_DIR }}", name)
                    self.assertRegex(run, r"cargo (build|rustc|check|nextest (archive|list)|test)|ci-macos-integration-archive.py", name)
                runs_tests = cargo_test_execution_lines(run) or any(command in run for command in (
                    "rust-test-gate.sh", "ci-windows-probes.py", "bun run test:unit", "bun test ",
                    "tests/macos-e2e/run.sh", "tests/windows-e2e/run.ps1",
                ))
                if runs_tests and not ("-- --list" in run and "-- --exact" not in run):
                    checked += 1
                    self.assertNotIn("CARGO_TARGET_DIR", env, name)
                    self.assertNotIn("CARGO_BUILD_TARGET_DIR", env, name)
                    self.assertNotIn("CARGO_BUILD_BUILD_DIR", env, name)
        self.assertGreater(checked, 10)
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/integration-shard/action.yml"))
        for step in action["runs"]["steps"]:
            if "rust-test-gate.sh" in step.get("run", ""):
                self.assertIn("unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR", step["run"])

    def test_nextest_is_on_native_path_before_install_reuse_or_cargo_invocation(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/setup-nextest/action.yml"))
        steps = action["runs"]["steps"]
        path = next(step for step in steps if step.get("name") == "Expose native cargo-nextest install on PATH")
        install = next(step for step in steps if step.get("name") == "Download and install cargo-nextest")
        self.assertLess(steps.index(path), steps.index(install))
        self.assertEqual(path["if"], "runner.environment == 'self-hosted'")
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            path_file = home / "github-path"
            result = subprocess.run(["bash", "-e", "-c", path["run"]], capture_output=True, text=True,
                                    env={**os.environ, "HOME": str(home), "GITHUB_PATH": str(path_file)})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(path_file.read_text().strip(), (home / ".cargo/bin").as_posix())

    def test_tests_workflow_has_no_obsolete_native_cleanup_leg(self) -> None:
        workflow = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows/tests.yml"))
        self.assertNotIn("native-ci-cleanup", workflow["jobs"])
        required = (REPO_ROOT / ".github/required-checks.txt").read_text()
        self.assertNotIn("Clean native CI state", required)

    def test_interleaved_runs_preserve_each_others_archives_and_warm_target(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "aft-ci"
            env_file = Path(tmp) / "env"
            with unittest.mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file), "GITHUB_PATH": str(Path(tmp) / "path")}), \
                 unittest.mock.patch.object(self.state.shutil, "disk_usage", return_value=unittest.mock.Mock(free=80 * 1024**3)), \
                 unittest.mock.patch.object(self.state, "setup_windows_tool_paths", return_value={}):
                first = self.state.run_directory(root, "100", "1")
                self.state.setup(root, first)
                archive = first / "macos-nextest.tar.zst"
                archive.write_bytes(b"first run")
                compiled = root / "target" / "warm-dependency"
                compiled.write_bytes(b"keep")
                second = self.state.run_directory(root, "101", "1")
                self.state.setup(root, second)
                self.assertEqual(archive.read_bytes(), b"first run")
                self.assertEqual(compiled.read_bytes(), b"keep")
                self.assertIn(f"AFT_CI_TARGET_DIR={(root / 'target').as_posix()}", env_file.read_text())
                self.assertIn(f"AFT_CI_ARCHIVE_DIR={second.as_posix()}", env_file.read_text())
                self.assertNotIn("CARGO_TARGET_DIR=", env_file.read_text())
                self.assertNotIn("CARGO_BUILD_TARGET_DIR=", env_file.read_text())
                self.assertNotIn("RUSTC_WRAPPER=", env_file.read_text())
                self.assertNotIn("SCCACHE_GHA_ENABLED=", env_file.read_text())
                self.assertNotIn("SHELL=", env_file.read_text())
            with unittest.mock.patch.object(self.state.Path, "home", return_value=Path(tmp)), \
                 unittest.mock.patch.object(self.state, "cleanup_processes"), \
                 unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "finalize"]), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_ENVIRONMENT": "self-hosted", "GITHUB_RUN_ID": "101", "GITHUB_RUN_ATTEMPT": "1"}):
                self.state.main()
            self.assertFalse(second.exists())
            self.assertEqual(archive.read_bytes(), b"first run")
            self.assertEqual(compiled.read_bytes(), b"keep")
            self.assertEqual(first, self.state.run_directory(root, "100", "2"))
            with self.assertRaises(ValueError):
                self.state.run_directory(root, "../target", "1")

    def test_native_cleanup_removes_private_outputs_without_clearing_shared_state(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            root = home / "aft-ci"
            run = self.state.run_directory(root, "100", "1")
            job = run / "attempt-1-job-fixture"
            output = job / "cargo-target" / "debug"
            output.mkdir(parents=True)
            (output / "aft").touch()
            (job / "aft").touch()
            archive = run / "archive.tar"
            archive.touch()
            warm = root / "target"
            warm.mkdir()
            (warm / "dependency").touch()
            with unittest.mock.patch.object(self.state.Path, "home", return_value=home), \
                 unittest.mock.patch.object(self.state, "cleanup_processes"), \
                 unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "cleanup"]), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_ENVIRONMENT": "self-hosted",
                                                       "GITHUB_RUN_ID": "100", "GITHUB_RUN_ATTEMPT": "1",
                                                       "AFT_CI_JOB_DIR": str(job)}):
                self.state.main()
            self.assertFalse(job.exists())
            self.assertTrue(archive.is_file())
            self.assertTrue((warm / "dependency").is_file())

    def test_hosted_setup_also_publishes_a_job_folder(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            runner_temp = Path(tmp).resolve()
            env = runner_temp / "env"
            with unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "setup"]), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_ENVIRONMENT": "github-hosted",
                                                       "RUNNER_TEMP": str(runner_temp), "GITHUB_ENV": str(env)}):
                self.state.main()
            values = dict(line.split("=", 1) for line in env.read_text().splitlines())
            job = Path(values["AFT_CI_JOB_DIR"])
            self.assertEqual(job.parent, runner_temp)
            self.assertTrue(job.is_dir())
            self.assertNotIn("AFT_CI_TARGET_DIR", values, "hosted builds use their workspace cache")

    def test_hosted_windows_path_setup_uses_git_for_windows(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git = root / "Git"
            expected = [git / part for part in ("bin", "cmd", "ucrt64/bin", "usr/bin")]
            for path in expected:
                path.mkdir(parents=True, exist_ok=True)
            (git / "cmd/git.exe").touch()
            (git / "bin/bash.exe").touch()
            path_file = root / "github-path"
            with unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "windows-git-path"]), \
                 unittest.mock.patch.object(
                     self.state.subprocess, "check_output", return_value=str(git / "ucrt64/libexec/git-core")
                 ), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_OS": "Windows", "GITHUB_PATH": str(path_file)}):
                self.state.main()
            self.assertEqual(
                path_file.read_text().splitlines(), [path.as_posix() for path in reversed(expected)]
            )

            with unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "windows-git-path"]), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_OS": "Linux", "GITHUB_PATH": str(path_file)}):
                with self.assertRaisesRegex(ValueError, "requires a Windows runner"):
                    self.state.main()

    def test_shared_target_is_cleaned_whole_only_above_the_runner_cap_on_self_hosted(self) -> None:
        for environment, cap, size, expected in (("github-hosted", 30, 78, False),
                                                  ("self-hosted", 30, 30, False), ("self-hosted", 30, 31, True),
                                                  ("self-hosted", 50, 31, False), ("self-hosted", 50, 50, False),
                                                  ("self-hosted", 50, 51, True)):
            with self.subTest(environment=environment, cap=cap, size=size), \
                 tempfile.TemporaryDirectory() as tmp, \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_ENVIRONMENT": environment}), \
                 unittest.mock.patch.object(self.state, "target_bytes", return_value=size * 1024**3) as measure, \
                 unittest.mock.patch.object(self.state.subprocess, "run") as run, \
                 unittest.mock.patch("builtins.print") as output:
                target = Path(tmp) / "target"
                fingerprint = target / "debug" / ".fingerprint" / "dep-1"
                fingerprint.parent.mkdir(parents=True)
                fingerprint.write_bytes(b"fingerprint")
                # A read-only file, as cargo and git leave on Windows, must not stop the clean.
                fingerprint.chmod(0o400)
                self.state.clean_oversized_target(target, cap)
                self.assertEqual(measure.call_count, int(environment == "self-hosted"))
                # The clean runs before the toolchain is on PATH, so it never runs cargo.
                run.assert_not_called()
                self.assertEqual(target.exists(), not expected)
                if expected:
                    self.assertIn(f"{size}.0 GiB", output.call_args.args[0])

    def test_setup_checks_shared_target_before_publishing_build_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "aft-ci"
            env_file = Path(tmp) / "env"
            def clean(target, target_max_gib):
                self.assertEqual(target, root / "target")
                self.assertEqual(target_max_gib, 30)
                self.assertFalse(env_file.exists())
                target.rmdir()
            with unittest.mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file)}), \
                 unittest.mock.patch.object(self.state, "setup_windows_tool_paths", return_value={}), \
                 unittest.mock.patch.object(self.state, "prune_run_archives"), \
                 unittest.mock.patch.object(self.state, "clean_oversized_target", side_effect=clean) as cleanup:
                self.state.setup(root, self.state.run_directory(root, "100", "1"), 30)
            cleanup.assert_called_once()
            self.assertTrue((root / "target").is_dir())
            self.assertTrue(env_file.exists())

    def test_native_state_action_passes_the_target_cap_to_setup(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/native-ci-state/action.yml"))
        self.assertEqual(action["inputs"]["target-max-gib"]["default"], "50")
        step = next(step for step in action["runs"]["steps"] if "AFT_CI_PHASE" in step.get("env", {}))
        self.assertEqual(step["env"]["AFT_CI_TARGET_MAX_GIB"], "${{ inputs.target-max-gib }}")
        self.assertIn('scripts/ci-native-state.py "$AFT_CI_PHASE" "$AFT_CI_TARGET_MAX_GIB"', step["run"])
        for args, cap in (([], 50), (["30"], 30), (["50"], 50)):
            with self.subTest(args=args), tempfile.TemporaryDirectory() as tmp, \
                 unittest.mock.patch.object(self.state.Path, "home", return_value=Path(tmp)), \
                 unittest.mock.patch.object(self.state, "cleanup_processes"), \
                 unittest.mock.patch.object(self.state, "setup") as setup, \
                 unittest.mock.patch.object(sys, "argv", ["ci-native-state.py", "setup", *args]), \
                 unittest.mock.patch.dict(os.environ, {"RUNNER_ENVIRONMENT": "self-hosted", "GITHUB_RUN_ID": "100", "GITHUB_RUN_ATTEMPT": "1"}):
                self.state.main()
                root = Path(tmp) / "aft-ci"
                setup.assert_called_once_with(root, root / "runs" / "100", cap)

    def test_target_size_deduplicates_hardlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            image = root / "image"
            image.write_bytes(b"artifact" * 1024)
            os.link(image, root / "alias")
            stat = image.stat()
            expected = stat.st_blocks * 512 if hasattr(stat, "st_blocks") else stat.st_size
            self.assertEqual(self.state.target_bytes(root), expected)

    def test_archive_pruning_keeps_fresh_boundary_and_current_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "aft-ci"
            now = 1_700_000_000
            folders = {}
            for name, age in (("stale", 86401), ("fresh", 86399), ("boundary", 86400), ("current", 90000)):
                folder = root / "runs" / name
                folder.mkdir(parents=True)
                (folder / "archive").write_bytes(b"keep unless stale")
                os.utime(folder, (now - age, now - age))
                folders[name] = folder
            target = root / "target"
            target.mkdir()
            (target / "warm-dependency").write_bytes(b"keep")
            os.utime(target, (1, 1))
            with unittest.mock.patch.object(self.state.time, "time", return_value=now), \
                 unittest.mock.patch.object(self.state.shutil, "disk_usage", return_value=unittest.mock.Mock(free=40 * 1024**3)):
                self.state.prune_run_archives(root, folders["current"])
            self.assertFalse(folders["stale"].exists())
            for name in ("fresh", "boundary", "current"):
                self.assertTrue(folders[name].exists(), name)
            self.assertEqual((target / "warm-dependency").read_bytes(), b"keep")

    def test_setup_low_disk_removes_all_other_runs_oldest_first(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "aft-ci"
            current = self.state.run_directory(root, "103", "1")
            folders = []
            for name, modified in (("102", 300), ("100", 100), ("101", 200)):
                folder = root / "runs" / name
                folder.mkdir(parents=True)
                os.utime(folder, (modified, modified))
                folders.append(folder)
            target = root / "target"
            target.mkdir()
            (target / "warm-dependency").write_bytes(b"keep")
            disk_usage = unittest.mock.Mock(side_effect=[unittest.mock.Mock(free=39 * 1024**3),
                                                        unittest.mock.Mock(free=45 * 1024**3)])
            with unittest.mock.patch.dict(os.environ, {"GITHUB_ENV": str(Path(tmp) / "env")}), \
                 unittest.mock.patch.object(self.state, "setup_windows_tool_paths", return_value={}), \
                 unittest.mock.patch.object(self.state.shutil, "disk_usage", disk_usage), \
                 unittest.mock.patch.object(self.state.shutil, "rmtree", wraps=self.state.shutil.rmtree) as remove, \
                 unittest.mock.patch("builtins.print") as output:
                self.state.setup(root, current)
            self.assertEqual([call.args[0].name for call in remove.call_args_list], ["100", "101", "102"])
            self.assertEqual(disk_usage.call_args_list, [unittest.mock.call(root), unittest.mock.call(root)])
            messages = [call.args[0] for call in output.call_args_list]
            self.assertIn("CI archive disk free before pruning: 39.0 GiB", messages)
            self.assertIn("CI archive disk free after pruning: 45.0 GiB", messages)
            self.assertTrue(current.exists())
            self.assertTrue(all(not folder.exists() for folder in folders))
            self.assertEqual((target / "warm-dependency").read_bytes(), b"keep")

    def test_low_disk_keeps_the_archive_of_a_run_that_is_still_active(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "aft-ci"
            now = 1_700_000_000
            folders = {}
            # "active" started its last job an hour ago and still has shards
            # queued behind other runs; "idle" is past every job's time limit.
            for name, age in (("idle", self.state.ACTIVE_RUN_SECONDS + 1),
                              ("active", 3600), ("current", 0)):
                folder = root / "runs" / name
                folder.mkdir(parents=True)
                (folder / "macos-nextest.tar.zst").write_bytes(b"archive")
                os.utime(folder, (now - age, now - age))
                folders[name] = folder
            disk_usage = unittest.mock.Mock(free=10 * 1024**3)
            with unittest.mock.patch.object(self.state.time, "time", return_value=now), \
                 unittest.mock.patch.object(self.state.shutil, "disk_usage", return_value=disk_usage), \
                 unittest.mock.patch("builtins.print"):
                self.state.prune_run_archives(root, folders["current"])
            self.assertFalse(folders["idle"].exists())
            self.assertTrue((folders["active"] / "macos-nextest.tar.zst").exists())
            self.assertTrue(folders["current"].exists())

    def test_cleanup_kills_native_test_descendants_but_not_runner_or_unrelated_processes(self) -> None:
        table = {
            1: (0, "/runner/Runner.Listener"), 2: (1, "/runner/Runner.Worker"),
            3: (2, "/usr/bin/python3"),
            10: (2, "/home/runner/aft-ci/target/debug/deps/integration-123"),
            11: (10, "/bin/bash"), 12: (11, "/bin/sleep"),
            20: (1, "/usr/bin/unrelated"),
        }
        self.assertEqual(self.state.leaked_processes(table, [Path("/home/runner/aft-ci")], 3), {10, 11, 12})
        windows = {3: (2, "C:\\Python\\python.exe"), 2: (1, "C:\\runner\\Runner.Worker.exe"),
                   10: (2, "C:\\Users\\Runner\\aft-ci\\target\\debug\\aft.exe"), 11: (10, "C:\\Windows\\cmd.exe")}
        self.assertEqual(self.state.leaked_processes(windows, [Path("c:/users/runner/aft-ci")], 3), {10, 11})

    def test_windows_git_path_matches_hosted_order_without_changing_shell(self) -> None:
        for layout in ("ucrt64", "clangarm64"):
            with self.subTest(layout=layout), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / "custom Git install"
                expected = [root / part for part in ("bin", "cmd", f"{layout}/bin", "usr/bin")]
                for path in expected:
                    path.mkdir(parents=True, exist_ok=True)
                (root / "cmd/git.exe").touch()
                path_file = Path(tmp) / "github-path"
                exec_path = root / layout / "libexec/git-core"
                self.assertEqual(self.state.windows_git_path_entries(exec_path), expected)
                self.state.publish_windows_git_path(exec_path, path_file)
                self.assertEqual(path_file.read_text().splitlines(), [path.as_posix() for path in reversed(expected)])
                if layout == "ucrt64":
                    self.assertEqual(self.state.windows_git_path_entries(root / "mingw64/libexec/git-core"), expected)

    def test_windows_git_path_rejects_missing_hosted_coreutils_directories(self) -> None:
        for missing in ("bin", "cmd", "ucrt64/bin", "usr/bin"):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                for part in ("bin", "cmd", "ucrt64/bin", "usr/bin"):
                    if part != missing:
                        (root / part).mkdir(parents=True, exist_ok=True)
                for marker in ("cmd/git.exe", "bin/bash.exe"):
                    if (root / marker).parent.is_dir():
                        (root / marker).touch()
                with self.assertRaisesRegex(RuntimeError, "PATH directories missing"):
                    self.state.windows_git_path_entries(root / "ucrt64/libexec/git-core")

    @staticmethod
    def managed_windows_rust(root):
        cargo = root / "cargo"
        rustup = root / "rustup"
        toolchain = rustup / "toolchains/stable-x86_64-pc-windows-msvc"
        for name in ("cargo", "rustc", "rustdoc", "rustup", "rustfmt", "cargo-clippy", "rust-analyzer"):
            binary = cargo / "bin" / f"{name}.exe"
            binary.parent.mkdir(parents=True, exist_ok=True)
            binary.write_text("administrator-managed proxy")
        for name in ("cargo", "rustc", "rustdoc"):
            binary = toolchain / "bin" / f"{name}.exe"
            binary.parent.mkdir(parents=True, exist_ok=True)
            binary.write_text("administrator-managed toolchain")
        source = toolchain / "lib/rustlib/src/rust/library/core/src/lib.rs"
        source.parent.mkdir(parents=True)
        source.write_text("administrator-managed standard library source")
        return cargo, rustup, source

    def test_windows_bootstrap_keeps_rustup_inherited_and_cargo_state_user_writable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cargo, rustup, _ = self.managed_windows_rust(root / "managed")
            user = root / "user"
            git = root / "custom Git"
            for part in ("bin", "cmd", "ucrt64/bin", "usr/bin"):
                (git / part).mkdir(parents=True, exist_ok=True)
            (git / "cmd/git.exe").touch()
            path_file = root / "github-path"
            with unittest.mock.patch.object(self.state.Path, "home", return_value=user), \
                 unittest.mock.patch.object(self.state.subprocess, "check_output", return_value=str(git / "ucrt64/libexec/git-core")), \
                 unittest.mock.patch.dict(os.environ, {"CARGO_HOME": str(cargo), "RUSTUP_HOME": str(rustup), "GITHUB_PATH": str(path_file)}):
                values = self.state.setup_windows_tool_paths()
                self.assertEqual(os.environ["RUSTUP_HOME"], str(rustup))
            self.assertEqual(values, {"CARGO_HOME": user / ".cargo", "RUSTUP_TOOLCHAIN": "stable-x86_64-pc-windows-msvc",
                                      "RUSTUP_AUTO_INSTALL": "0"})
            self.assertTrue((user / ".cargo/bin").is_dir())
            self.assertEqual(path_file.read_text().splitlines()[-2:], [(cargo / "bin").as_posix(), (user / ".cargo/bin").as_posix()])
            self.assertFalse((cargo / "registry").exists())

    def test_windows_bootstrap_refuses_missing_rust_or_a_writable_home_inside_the_installation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cargo, rustup, source = self.managed_windows_rust(root / "managed")
            with self.assertRaisesRegex(RuntimeError, "outside the shared Rust installation"):
                self.state.windows_rust_environment(cargo, rustup, cargo / "mutable")
            self.assertFalse((cargo / "mutable").exists())
            source.unlink()
            with self.assertRaisesRegex(RuntimeError, re.escape(str(source))):
                self.state.windows_rust_environment(cargo, rustup, root / "user-cargo")
            self.assertFalse((root / "user-cargo").exists())

    def test_windows_toolchain_probe_is_read_only_and_rejects_missing_requirements(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/native-ci-state/action.yml"))
        probe = next(step for step in action["runs"]["steps"] if step.get("name") == "Verify installed Windows Rust toolchain (read-only)")
        self.assertNotRegex(probe["run"], r"rustup\s+(update|install|default|toolchain\s+(install|add)|target\s+add|component\s+add)")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = {
                "rustup": '#!/bin/sh\ncase "$*" in\nshow) echo stable-x86_64-pc-windows-msvc;;\n"target list --installed") printf "%s\\n" "$FAKE_TARGETS";;\n"component list --installed") printf "%s\\n" "$FAKE_COMPONENTS";;\n*) echo "Mutation or unexpected rustup command: $*" >&2; exit 99;;\nesac\n',
                "rustc": '#!/bin/sh\necho "rustc 1.99.0 (fixture)"\n',
                "cargo": '#!/bin/sh\necho "cargo 1.99.0 (fixture)"\n',
            }
            for name, text in scripts.items():
                path = root / name
                path.write_text(text)
                path.chmod(0o755)
            components = "rustfmt-x86_64-pc-windows-msvc\nclippy-x86_64-pc-windows-msvc\nrust-analyzer-x86_64-pc-windows-msvc\nrust-src"
            for target, installed, available, version, error in (
                ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc", components, "1.99.0", ""),
                ("aarch64-pc-windows-msvc", "aarch64-pc-windows-msvc", components, "1.99.0", ""),
                ("aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc", components, "", "Missing target"),
                ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc", components.replace("\nrust-src", ""), "", "Missing component rust-src"),
                ("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc", components, "1.98.0", "differs from release producer"),
            ):
                with self.subTest(target=target, error=error):
                    result = subprocess.run(["bash", "-c", probe["run"]], capture_output=True, text=True,
                                            env={**os.environ, "PATH": str(root) + os.pathsep + os.environ["PATH"],
                                                 "FAKE_TARGETS": installed, "FAKE_COMPONENTS": available,
                                                 "AFT_CI_RUST_TARGET": target, "AFT_CI_RUST_VERSION": version,
                                                 "RUSTUP_HOME": str(root / "managed-rustup")})
                    if error:
                        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn(error, result.stdout + result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_windows_jq_preflight_fails_before_tests_when_the_managed_helper_is_unavailable(self) -> None:
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/native-ci-state/action.yml"))
        step = next(step for step in action["runs"]["steps"] if step.get("name") == "Verify administrator-installed Windows jq")
        self.assertEqual(step["if"], "runner.os == 'Windows' && runner.environment == 'self-hosted' && inputs.phase == 'setup'")
        self.assertNotRegex(step["run"], r"(?i)\b(winget|choco|scoop|Install-Package|curl)\b")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            jq = root / "jq"
            for output, code, message in ((None, 0, "jq is missing"), ("broken", 7, "cannot report its version"),
                                           ("not a jq version", 0, "Unexpected jq version response"), ("jq-1.8.1", 0, "")):
                with self.subTest(output=output, code=code):
                    if output is not None:
                        jq.write_text("#!/bin/sh\nprintf '%s\\n' " + shlex.quote(output) + f"\nexit {code}\n")
                        jq.chmod(0o755)
                    result = subprocess.run(["/bin/bash", "-c", step["run"]], capture_output=True, text=True,
                                            env={**os.environ, "PATH": str(root)})
                    if message:
                        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn(message, result.stdout + result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn("Managed jq: jq-1.8.1", result.stdout)

    def test_self_hosted_workflows_validate_system_python_instead_of_running_its_installer(self) -> None:
        suites = self.suites + [workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows" / name))
                                for name in ("tests.yml", "release.yml", "_release-macos.yml")]
        checked = 0
        for suite in suites:
            for name, job in suite["jobs"].items():
                if "self-hosted" not in job.get("runs-on", []):
                    continue
                checked += 1
                setup = next(i for i, step in enumerate(job["steps"])
                             if step.get("uses") == "./.github/actions/native-ci-state")
                for i, step in enumerate(job["steps"]):
                    if step.get("uses") == "actions/setup-python@v6":
                        self.assertEqual(step["if"], "runner.environment == 'github-hosted'", name)
                    if re.search(r"\bpython(?:3)?\s", step.get("run", "")):
                        self.assertLess(setup, i, name)
        self.assertEqual(checked, 2)
        action = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/actions/native-ci-state/action.yml"))
        steps = action["runs"]["steps"]
        self.assertEqual(steps[0]["name"], "Validate system Python on the native runner")
        self.assertEqual(steps[0]["if"], "runner.environment == 'self-hosted'")
        setup = next(step for step in steps if "AFT_CI_PHASE" in step.get("env", {}))
        self.assertIn('python="$AFT_CI_PYTHON"', setup["run"])
        self.assertEqual(setup["if"], "inputs.phase != 'python'")

    def test_system_python_probe_rejects_313_and_accepts_314_or_newer(self) -> None:
        match = re.search(r"probe='(.*?)'\n", self.system_python_preflight(), re.DOTALL)
        assert match is not None
        code = match.group(1)
        for version, passes in (((3, 13, 9), False), ((3, 14, 0), True), ((3, 15, 0), True)):
            with self.subTest(version=version):
                result = subprocess.run([sys.executable, "-B", "-c",
                                         f"import sys; sys.version_info = {version!r}\n" + code],
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)
                if not passes:
                    self.assertIn("older than required 3.14", result.stderr)

    @staticmethod
    def system_python_preflight():
        # The small workflow parser strips nested scalar indentation. Execute
        # the literal YAML body so Python's indented version check is preserved.
        source = (REPO_ROOT / ".github/actions/native-ci-state/action.yml").read_text()
        match = re.search(r"      run: \|\n((?:        [^\n]*\n|\n)+)", source)
        assert match is not None
        return textwrap.dedent(match.group(1))

    def run_system_python_preflight(self, mode):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools = root / "tools"
            installation = root / "system Python"
            tools.mkdir()
            installation.mkdir()
            (installation / "Scripts").mkdir()
            command_directory = installation if mode == "launcher" else tools
            for name in ("python3.14", "python", "python3"):
                if mode == "launcher" and name == "python3.14":
                    continue
                path = command_directory / name
                prefix = "another installation" if mode == "mismatched" and name == "python3" else "same installation"
                identity = (root / prefix).as_posix()
                executable = (installation / "python.exe").as_posix() if mode == "launcher" else path.as_posix()
                text = "#!/bin/sh\n"
                if mode == "old":
                    text += 'echo "Python 3.13.9 is older than required 3.14" >&2\nexit 1\n'
                elif mode == "missing" and name == "python3":
                    continue
                else:
                    text += "printf '%s\\r\\n' " + " ".join(shlex.quote(part) for part in (
                        executable, identity, "3.14.1 (administrator-managed build)",
                    )) + "\n"
                path.write_text(text)
                path.chmod(0o755)
            if mode == "launcher":
                launcher = tools / "py"
                launcher.write_text("#!/bin/sh\nprintf '%s\\n' " + " ".join(shlex.quote(part) for part in (
                    (installation / "python.exe").as_posix(), (root / "same installation").as_posix(),
                    "3.14.1 (administrator-managed build)",
                )) + "\n")
                launcher.chmod(0o755)
            env_file, path_file = root / "github-env", root / "github-path"
            result = subprocess.run(["/bin/bash", "-c", self.system_python_preflight()],
                                    capture_output=True, text=True,
                                    env={**os.environ, "PATH": str(tools), "RUNNER_OS": "Windows" if mode == "launcher" else "macOS",
                                         "GITHUB_ENV": str(env_file), "GITHUB_PATH": str(path_file)})
            return result, env_file.read_text() if env_file.exists() else "", path_file.read_text() if path_file.exists() else ""

    def test_system_python_preflight_publishes_validated_aliases_or_fails_before_exporting(self) -> None:
        for mode, error in (("matching", ""), ("launcher", ""), ("old", "System Python 3.14+ is required"),
                            ("missing", "Missing python3"), ("mismatched", "different Python installation or build")):
            with self.subTest(mode=mode):
                result, env, path = self.run_system_python_preflight(mode)
                if error:
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn(error, result.stdout + result.stderr)
                    self.assertEqual(env, "")
                    self.assertEqual(path, "")
                else:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("AFT_CI_PYTHON=", env)
                    self.assertTrue(path.strip())
                    self.assertIn("System python:", result.stdout)
                    self.assertIn("System python3:", result.stdout)

    def test_cleanup_includes_the_injected_e2e_executable_cache(self) -> None:
        # cleanup_processes protects its own process, so the fake leaked PID must
        # never equal this test's PID (fresh job sandboxes hand out small PIDs).
        leaked = os.getpid() + 1
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            local = home / "localappdata"
            binary = (local / "aft/bin/v1/aft.exe" if os.name == "nt"
                      else home / ".cache/aft/bin/v1/aft")
            with unittest.mock.patch.object(self.state.Path, "home", return_value=home), \
                 unittest.mock.patch.object(self.state, "process_table", return_value={leaked: (0, str(binary))}), \
                 unittest.mock.patch.object(self.state.os, "kill") as kill, \
                 unittest.mock.patch.object(self.state.subprocess, "run") as run, \
                 unittest.mock.patch.dict(os.environ, {"GITHUB_WORKSPACE": str(home / "workspace"), "LOCALAPPDATA": str(local)}):
                self.state.cleanup_processes(home / "aft-ci")
            if os.name == "nt":
                self.assertEqual(run.call_args.args[0], ["taskkill", "/T", "/F", "/PID", str(leaked)])
            else:
                kill.assert_called_once_with(leaked, self.state.signal.SIGKILL)


class CortexkitTrackingGateTests(unittest.TestCase):
    """Only allowlisted .cortexkit/ files may be tracked, and CI must say so."""

    ROOT = Path(__file__).resolve().parents[2]
    SCRIPT = ROOT / "scripts/check-cortexkit-tracking.sh"
    # Hide the user's and system's Git config so a personal global excludes
    # file cannot change what the fixture repository ignores.
    GIT_ENV = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}

    def _git(self, repo: Path, *args: str) -> None:
        subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, env=self.GIT_ENV)

    def _check(self, repo: Path) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", str(self.SCRIPT), str(repo)],
            capture_output=True, text=True, check=False, env=self.GIT_ENV,
        )

    def _fixture(self, root: Path) -> Path:
        """A fresh repository carrying this checkout's real .gitignore.

        A fresh `git init` has no local excludes, so it sees exactly what a CI
        clone sees: only the committed ignore rules.
        """
        repo = root / "repo"
        repo.mkdir()
        self._git(repo, "init", "-q")
        (repo / ".gitignore").write_text((self.ROOT / ".gitignore").read_text())
        return repo

    def test_landing_policy_job_runs_the_cortexkit_tracking_check(self) -> None:
        workflow = workflow_gates.parse_workflow(str(self.ROOT / ".github/workflows/tests.yml"))
        steps = workflow["jobs"]["landing-policy"]["steps"]
        matches = [step for step in steps if step.get("run") == "scripts/check-cortexkit-tracking.sh"]
        self.assertEqual(len(matches), 1, "Landing policy must run the .cortexkit tracking check once")
        self.assertNotIn("if", matches[0], "the tracking check must run on every Landing policy event")
        self.assertNotIn("continue-on-error", matches[0])

    def test_committed_ignore_rules_keep_private_cortexkit_files_out(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))

            def ignored(path: str) -> bool:
                result = subprocess.run(
                    ["git", "-C", str(repo), "check-ignore", "-q", "--no-index", path],
                    check=False, env=self.GIT_ENV,
                )
                self.assertIn(result.returncode, (0, 1), path)
                return result.returncode == 0

            for path in (
                ".cortexkit/alfonso/drafts/plan.md",
                ".cortexkit/alfonso/reports/audit.md",
                ".cortexkit/internal-docs/investigations/note.md",
                ".cortexkit/scripts/tool.sh",
                ".cortexkit/new-private-folder/file.txt",
                ".cortexkit/skills/example/SKILL.md",
            ):
                with self.subTest(private=path):
                    self.assertTrue(ignored(path))
            for path in (
                ".cortexkit/release-notes/v1.0.0.md",
                ".cortexkit/rules/example.md",
                ".cortexkit/WORKER.md",
                ".cortexkit/aft.jsonc",
                ".cortexkit/prefrontal.jsonc",
            ):
                with self.subTest(shared=path):
                    self.assertFalse(ignored(path))

    def test_check_fails_listing_a_force_added_file_and_passes_once_untracked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            draft = repo / ".cortexkit/alfonso/drafts/plan.md"
            draft.parent.mkdir(parents=True)
            draft.write_text("private\n")
            (repo / ".cortexkit/WORKER.md").write_text("guide\n")
            self._git(repo, "add", ".gitignore", ".cortexkit/WORKER.md")
            self._git(repo, "add", "-f", ".cortexkit/alfonso/drafts/plan.md")

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn(".cortexkit/alfonso/drafts/plan.md", red.stderr)
            self.assertNotIn(".cortexkit/WORKER.md", red.stderr)

            self._git(repo, "rm", "--cached", "-q", ".cortexkit/alfonso/drafts/plan.md")
            green = self._check(repo)
            self.assertEqual(green.returncode, 0, green.stdout + green.stderr)
            self.assertTrue(draft.exists(), "git rm --cached must keep the working copy")

    def test_check_rejects_tracked_file_reincluded_by_ignore_rules(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            private = repo / ".cortexkit/notes.md"
            private.parent.mkdir(parents=True)
            private.write_text("private\n")
            with (repo / ".gitignore").open("a") as ignore_rules:
                ignore_rules.write("\n!/.cortexkit/notes.md\n")
            self._git(repo, "add", ".gitignore", ".cortexkit/notes.md")

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn(".cortexkit/notes.md", red.stderr)
            self.assertIn("outside the .cortexkit/ allowlist", red.stderr)

    def test_check_rejects_a_force_added_legacy_skill(self) -> None:
        # Skills now live in .agents/skills; .cortexkit/skills is no longer shared.
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            legacy = repo / ".cortexkit/skills/example/SKILL.md"
            legacy.parent.mkdir(parents=True)
            legacy.write_text("skill\n")
            self._git(repo, "add", "-f", ".cortexkit/skills/example/SKILL.md")

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn(".cortexkit/skills/example/SKILL.md", red.stderr)

    def test_check_rejects_jsonc_settings_in_subfolders(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            nested = repo / ".cortexkit/sub/x.jsonc"
            nested.parent.mkdir(parents=True)
            nested.write_text("private\n")
            self._git(repo, "add", "-f", ".cortexkit/sub/x.jsonc")

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn(".cortexkit/sub/x.jsonc", red.stderr)
            self.assertIn("outside the .cortexkit/ allowlist", red.stderr)

    def test_check_prints_a_forbidden_newline_path_unambiguously(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            path = ".cortexkit/private\nnotes.md"
            private = repo / path
            private.parent.mkdir(parents=True)
            private.write_text("private\n")
            self._git(repo, "add", "-f", path)

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn("$'.cortexkit/private\\nnotes.md'", red.stderr)
            self.assertNotIn(path, red.stderr)

    def test_check_allows_every_shared_cortexkit_path(self) -> None:
        for path in (
            ".cortexkit/release-notes/v1.0.0.md",
            ".cortexkit/release-notes/日本語.md",
            ".cortexkit/rules/example.md",
            ".cortexkit/WORKER.md",
            ".cortexkit/aft.jsonc",
            ".cortexkit/prefrontal.jsonc",
            ".cortexkit/other-tool.jsonc",
        ):
            with self.subTest(path=path), tempfile.TemporaryDirectory() as tmp:
                repo = self._fixture(Path(tmp))
                shared = repo / path
                shared.parent.mkdir(parents=True, exist_ok=True)
                shared.write_text("shared\n")
                self._git(repo, "add", "-f", path)

                green = self._check(repo)
                self.assertEqual(green.returncode, 0, green.stdout + green.stderr)

    def test_check_returns_2_when_git_ls_files_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            not_a_repo = Path(tmp) / "not-a-repo"
            not_a_repo.mkdir()

            red = self._check(not_a_repo)
            self.assertEqual(red.returncode, 2, red.stdout + red.stderr)
            self.assertIn("git ls-files failed", red.stderr)

    def test_check_rejects_tracked_aft_ci_staging_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._fixture(Path(tmp))
            archive = repo / ".aft-ci/subc-core/tag/ck-subc-linux-x64.zip"
            archive.parent.mkdir(parents=True)
            archive.write_text("staged archive\n")
            self.assertEqual(self._check(repo).returncode, 0)
            self._git(repo, "add", ".aft-ci")

            red = self._check(repo)
            self.assertEqual(red.returncode, 1, red.stdout + red.stderr)
            self.assertIn("files under .aft-ci/ are build-server staging and must never be committed: git rm --cached <path>", red.stderr)
            self.assertIn(".aft-ci/subc-core/tag/ck-subc-linux-x64.zip", red.stderr)

            self._git(repo, "rm", "--cached", "-q", ".aft-ci/subc-core/tag/ck-subc-linux-x64.zip")
            green = self._check(repo)
            self.assertEqual(green.returncode, 0, green.stdout + green.stderr)
            self.assertTrue(archive.exists())


REPO_ROOT = Path(__file__).resolve().parents[2]
UPLOAD_RETRY = "./.github/actions/upload-artifact-retry"
DOWNLOAD_RETRY = "./.github/actions/download-artifact-retry"
RETRY_ACTIONS = (UPLOAD_RETRY, DOWNLOAD_RETRY)
DIRECT_ARTIFACT_PREFIXES = ("actions/upload-artifact@", "actions/download-artifact@")

# Direct, single-attempt artifact steps that a required check may still run,
# keyed by (file, job, step id). Each one must be continue-on-error and have a
# fallback, so the artifact service failing cannot fail the check.
SINGLE_ATTEMPT_ALLOWED = {
    # The gate builds the binary itself when this download fails.
    (".github/workflows/tests.yml", "search-quality-gate", "download-release-aft"),
}

# Artifacts whose contents a later required job reads. Their uploads must keep
# failing the producing job when a file is missing.
REQUIRED_DATA_UPLOADS = {
    "linux-nextest-archive",
    "macos-nextest-archive",
    "macos-libtest-archive",
    "macos-bin-archive",
    WINDOWS_ARCHIVE_ARTIFACT,
    "e2e-linux-${{ inputs.cargo_profile }}-binary",
    "e2e-opencode2-${{ inputs.cargo_profile }}-binary",
    "search-quality-aft-${{ github.sha }}",
    "queue-context-${{ github.sha }}",
}


def _local_target(uses: str) -> Path | None:
    """Map a local `uses:` reference to the file GitHub would load for it."""
    if not uses.startswith("./"):
        return None
    target = REPO_ROOT / uses[2:]
    return target if target.suffix in (".yml", ".yaml") else target / "action.yml"


def required_check_steps() -> list[tuple[str, str, dict]]:
    """Every step a merge-queue run of tests.yml can execute, as
    (repo-relative file, job id, step). Reusable workflows and local composite
    actions are followed, so a new suite or shared action is covered without
    anyone remembering to list it here. Composite steps report job "(composite)".
    """
    pending = [REPO_ROOT / ".github/workflows/tests.yml"]
    seen: set[Path] = set()
    found: list[tuple[str, str, dict]] = []
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        seen.add(path)
        document = workflow_gates.parse_workflow(str(path))
        relative = str(path.relative_to(REPO_ROOT))
        groups: list[tuple[str, list]] = []
        jobs = document.get("jobs")
        if isinstance(jobs, dict):
            for job_id, job in jobs.items():
                if not isinstance(job, dict):
                    continue
                target = _local_target(str(job.get("uses") or ""))
                if target is not None:
                    pending.append(target)
                groups.append((job_id, job.get("steps") or []))
        runs = document.get("runs")
        if isinstance(runs, dict):
            groups.append(("(composite)", runs.get("steps") or []))
        for job_id, steps in groups:
            for step in steps:
                if not isinstance(step, dict):
                    continue
                found.append((relative, job_id, step))
                target = _local_target(str(step.get("uses") or ""))
                if target is not None:
                    pending.append(target)
    return found


class ArtifactRetryTests(unittest.TestCase):
    """GitHub's artifact service can time out for minutes at a time. An upload
    or download that a required check runs must retry instead of failing a run
    whose tests passed, and must still fail closed once the retries run out.
    The only exceptions are listed in SINGLE_ATTEMPT_ALLOWED: steps whose
    failure the check survives through a fallback."""

    def setUp(self) -> None:
        self.steps = required_check_steps()

    def calls(self, action: str) -> list[tuple[str, str, dict]]:
        return [entry for entry in self.steps if entry[2].get("uses") == action]

    def test_traversal_reaches_the_unit_and_e2e_suites_and_shard_action(self) -> None:
        files = {relative for relative, _, _ in self.steps}
        for expected in (
            ".github/workflows/tests.yml",
            ".github/workflows/_unit-suite.yml",
            ".github/workflows/_e2e-suite.yml",
            ".github/actions/integration-shard/action.yml",
            ".github/actions/upload-artifact-retry/action.yml",
            ".github/actions/download-artifact-retry/action.yml",
        ):
            self.assertIn(expected, files)

    def test_download_action_delegates_to_the_bounded_downloader(self) -> None:
        document = workflow_gates.parse_workflow(str(_local_target(DOWNLOAD_RETRY)))
        self.assertEqual(document["runs"]["using"], "composite")
        step, = document["runs"]["steps"]
        self.assertEqual(step["if"], "${{ !cancelled() }}")
        self.assertNotIn("continue-on-error", step)
        self.assertNotIn("uses", step)
        self.assertIn("scripts/ci-download-artifact.py", step["run"])
        self.assertEqual(step["env"], {
            "GITHUB_TOKEN": "${{ github.token }}",
            "ARTIFACT_NAME": f"{ARTIFACT_PREFIX}${{{{ inputs.name }}}}",
            "ARTIFACT_DEST": "${{ inputs.path }}",
            "ARTIFACT_ZSTD": "${{ inputs.verify-zstd }}",
        })

    def test_artifact_consumers_get_actions_read_through_reusable_workflows(self) -> None:
        unit = "./.github/workflows/_unit-suite.yml"
        e2e = "./.github/workflows/_e2e-suite.yml"
        for path in ("tests.yml", "rust-pr-advisory.yml"):
            workflow = workflow_gates.parse_workflow(str(REPO_ROOT / ".github/workflows" / path))
            for name, job in workflow["jobs"].items():
                if job.get("uses") in (unit, e2e):
                    with self.subTest(workflow=path, job=name):
                        self.assertEqual(job["permissions"]["actions"], "read")

    def test_nextest_archive_uploads_include_the_producer_size(self) -> None:
        archives = set()
        for relative, _, step in self.calls(UPLOAD_RETRY):
            if relative != ".github/workflows/_unit-suite.yml":
                continue
            paths = step["with"]["path"].splitlines()
            for path in paths:
                if path.endswith("-nextest.tar.zst"):
                    archives.add(path.rsplit("/", 1)[-1])
                    self.assertIn(f"{path}.size", paths)
        self.assertEqual(archives, {
            "linux-nextest.tar.zst", "macos-nextest.tar.zst", "macos-libtest-nextest.tar.zst",
            "macos-bin-nextest.tar.zst", "windows-nextest.tar.zst",
        })

    def test_required_check_artifact_steps_use_the_retrying_actions(self) -> None:
        wrappers = {str(_local_target(action).relative_to(REPO_ROOT)) for action in RETRY_ACTIONS}
        offenders = []
        allowed_seen = set()
        for relative, job_id, step in self.steps:
            uses = str(step.get("uses") or "")
            if relative in wrappers or not uses.startswith(DIRECT_ARTIFACT_PREFIXES):
                continue
            key = (relative, job_id, step.get("id"))
            if key in SINGLE_ATTEMPT_ALLOWED:
                allowed_seen.add(key)
                self.assertEqual(step.get("continue-on-error"), "true", key)
                continue
            offenders.append(f"{relative} job {job_id}: {step.get('name') or uses}")
        self.assertEqual(
            offenders,
            [],
            "artifact steps in required checks must use "
            f"{UPLOAD_RETRY} or {DOWNLOAD_RETRY}, not a single attempt",
        )
        self.assertEqual(allowed_seen, SINGLE_ATTEMPT_ALLOWED, "stale single-attempt allowance")
        self.assertGreaterEqual(len(self.calls(UPLOAD_RETRY)), len(REQUIRED_DATA_UPLOADS))
        self.assertGreaterEqual(len(self.calls(DOWNLOAD_RETRY)), 8)

    def test_retry_call_sites_are_never_continue_on_error(self) -> None:
        for action in RETRY_ACTIONS:
            for relative, job_id, step in self.calls(action):
                with self.subTest(file=relative, job=job_id, name=step.get("with", {}).get("name")):
                    self.assertNotIn("continue-on-error", step)

    def test_required_data_uploads_still_fail_on_missing_files(self) -> None:
        by_name = {
            step.get("with", {}).get("name"): step for _, _, step in self.calls(UPLOAD_RETRY)
        }
        for name in sorted(REQUIRED_DATA_UPLOADS):
            with self.subTest(artifact=name):
                self.assertIn(name, by_name)
                self.assertEqual(by_name[name]["with"].get("if-no-files-found"), "error")

    def test_upload_action_tries_three_times_with_growing_pauses(self) -> None:
        document = workflow_gates.parse_workflow(str(_local_target(UPLOAD_RETRY)))
        self.assertEqual(document["runs"]["using"], "composite")
        steps = document["runs"]["steps"]
        a1, w2, a2, w3, a3 = steps
        attempts = [a1, a2, a3]
        self.assertEqual([step.get("uses") for step in attempts], ["actions/upload-artifact@v4"] * 3)
        self.assertEqual([step["id"] for step in attempts], ["attempt-1", "attempt-2", "attempt-3"])
        self.assertEqual(a1["if"], "${{ !cancelled() }}")
        for index, wait, pause in ((1, w2, 60), (2, w3, 120)):
            retry_if = f"${{{{ !cancelled() && steps.attempt-{index}.outcome == 'failure' }}}}"
            self.assertEqual(wait["if"], retry_if)
            self.assertEqual(wait["shell"], "bash")
            self.assertEqual(wait["run"].splitlines()[0], f"sleep {pause}")
            self.assertEqual(attempts[index]["if"], retry_if)
        self.assertEqual([step.get("continue-on-error") for step in attempts], ["true", "true", None])
        inputs = document["inputs"]
        for step in attempts:
            for name in inputs:
                prefix = ARTIFACT_PREFIX if name == "name" else ""
                self.assertEqual(step["with"][name], f"{prefix}${{{{ inputs.{name} }}}}")
        self.assertEqual(inputs["if-no-files-found"]["default"], "warn")
        self.assertNotIn("overwrite", a1["with"])
        self.assertEqual([step["with"].get("overwrite") for step in attempts[1:]], ["true", "true"])


# Leave time outside the known caps for a retrying upload or other job steps.
RETRY_MARGIN_MINUTES = 5.0

# The word `timeout` followed by a duration, as the coreutils command is
# written (a `--timeout` flag does not match), with its options. `-k`/`-s`
# take their value as a separate word. This is a text match, not a shell
# parse, so a quoted "timeout 5m" would also count.
_SHELL_TIMEOUT = re.compile(
    r"(?<![-\w])timeout\s+"
    r"((?:(?:-k|-s|--kill-after|--signal)\s+\S+\s+|-\S+\s+)*)"
    r"(\d+(?:\.\d+)?)([smhd]?)(?=\s)"
)
_KILL_AFTER = re.compile(r"(?:--kill-after=|-k\s+)(\d+(?:\.\d+)?)([smhd]?)")
_MINUTES_PER_UNIT = {"": 1 / 60, "s": 1 / 60, "m": 1.0, "h": 60.0, "d": 1440.0}


def step_cap_minutes(step: dict) -> float:
    """A step's declared cap in minutes. The `timeout` commands found in its
    script are summed (they run one after another), each with any
    --kill-after grace added; when the step also sets `timeout-minutes`, the
    smaller of the two applies. 0 means the step declares no cap."""
    step_limit = float(step["timeout-minutes"]) if "timeout-minutes" in step else 0.0
    shell_limit = 0.0
    run = step.get("run")
    if isinstance(run, str):
        for options, number, unit in _SHELL_TIMEOUT.findall(run):
            shell_limit += float(number) * _MINUTES_PER_UNIT[unit]
            kill = _KILL_AFTER.search(options)
            if kill:
                shell_limit += float(kill.group(1)) * _MINUTES_PER_UNIT[kill.group(2)]
    if step_limit and shell_limit:
        return min(step_limit, shell_limit)
    return step_limit or shell_limit


def expanded_steps(steps: list) -> list[dict]:
    """A job's steps with local composite actions replaced by their own steps,
    except the retry actions, which stay as single steps to be found."""
    expanded: list[dict] = []
    for step in steps:
        if not isinstance(step, dict):
            continue
        uses = str(step.get("uses") or "")
        target = _local_target(uses)
        if uses in RETRY_ACTIONS or target is None or target.name != "action.yml":
            expanded.append(step)
            continue
        runs = workflow_gates.parse_workflow(str(target)).get("runs") or {}
        expanded.extend(expanded_steps(runs.get("steps") or []))
    return expanded


def retry_job_budgets() -> list[tuple[str, str, float, float]]:
    """Collect job timeouts, including capped steps before the last artifact
    transfer and the full download retry budgets."""
    downloader = runpy.run_path(str(REPO_ROOT / "scripts/ci-download-artifact.py"))
    files = sorted({
        relative for relative, _, _ in required_check_steps()
        if relative.startswith(".github/workflows/")
    })
    budgets = []
    for relative in files:
        jobs = workflow_gates.parse_workflow(str(REPO_ROOT / relative)).get("jobs") or {}
        for job_id, job in jobs.items():
            if not isinstance(job, dict):
                continue
            steps = expanded_steps(job.get("steps") or [])
            retries = [i for i, step in enumerate(steps) if step.get("uses") in RETRY_ACTIONS]
            if not retries:
                continue
            caps = sum(step_cap_minutes(step) for step in steps[: retries[-1]])
            runner = str(job.get("runs-on", ""))
            archive_cap = "LINUX_ARCHIVE_SECONDS"
            if "ubuntu-" not in runner and ("macos-" in runner or "windows-" in runner):
                archive_cap = "OTHER_ARCHIVE_SECONDS"
            pauses = downloader["RETRY_PAUSES"]
            for step in steps:
                if step.get("uses") == DOWNLOAD_RETRY:
                    cap = archive_cap if step["with"].get("verify-zstd") else "SMALL_ARTIFACT_SECONDS"
                    caps += (len(pauses) + 1) * downloader[cap] / 60 + sum(pauses) / 60
            # GitHub's default job timeout is 360 minutes.
            raw_timeout = job.get("timeout-minutes", "360")
            arm64_switch = re.fullmatch(r"\$\{\{ inputs\.windows_arm64_only && (\d+) \|\| (\d+) \}\}", raw_timeout)
            # The tighter budget must leave enough time for retries on either runner.
            timeout = min(map(float, arm64_switch.groups())) if arm64_switch else float(raw_timeout)
            budgets.append((relative, job_id, timeout, caps))
    return budgets


class ArtifactRetryTimeBudgetTests(unittest.TestCase):
    """A job that hits its own timeout is cancelled before its later steps run,
    so a retrying upload placed after a capped test step must still fit inside
    the job's timeout when that step uses its whole cap."""

    def test_jobs_with_retrying_transfers_leave_time_beyond_their_inner_caps(self) -> None:
        short = [
            f"{relative} job {job_id}: timeout-minutes {timeout:g} < inner caps "
            f"{caps:g} + {RETRY_MARGIN_MINUTES:g}"
            for relative, job_id, timeout, caps in retry_job_budgets()
            if timeout < caps + RETRY_MARGIN_MINUTES
        ]
        self.assertEqual(short, [], "raise these jobs' timeout-minutes; do not shrink their test caps")

    def test_budget_scan_sees_the_capped_opencode2_matrix(self) -> None:
        budgets = {(relative, job_id): caps for relative, job_id, _, caps in retry_job_budgets()}
        self.assertGreaterEqual(len(budgets), 15)
        self.assertAlmostEqual(budgets[(".github/workflows/_e2e-suite.yml", "e2e-opencode2-linux")], 28.5)
        # A nested download and a job with multiple sequential downloads both count.
        self.assertEqual(budgets[(".github/workflows/_unit-suite.yml", "unit-macos-nextest")], 15)
        self.assertEqual(budgets[(".github/workflows/_unit-suite.yml", "unit-macos-inventory-proof")], 51)

    def test_step_caps_read_timeout_commands_and_step_limits(self) -> None:
        for step, minutes in (
            ({"run": "timeout --signal=TERM --kill-after=30s 22m bash run.sh"}, 22.5),
            ({"run": "timeout -k 60 10m make\ntimeout 90 make check"}, 12.5),
            ({"run": "time bun test --timeout 30000 src/"}, 0.0),
            ({"run": "timeout 1h make", "timeout-minutes": "15"}, 15.0),
            ({"timeout-minutes": "7"}, 7.0),
            ({"uses": "actions/checkout@v5"}, 0.0),
        ):
            with self.subTest(step=step):
                self.assertAlmostEqual(step_cap_minutes(step), minutes)


if __name__ == "__main__":
    unittest.main()
