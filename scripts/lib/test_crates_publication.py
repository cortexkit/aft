#!/usr/bin/env python3
"""Keep crates.io failures isolated and retries bound to a shipped tag."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("workflow_gates", Path(__file__).with_name("workflow-gates.py"))
assert SPEC is not None and SPEC.loader is not None
parser = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(parser)
AREA_AND_UPPER_CRATES = ("aft-edit", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install", "aft-engine", "aft-tools", "aft-subc")
SPLIT_CRATES = ("aft-compress", "aft-net", "aft-documents", *AREA_AND_UPPER_CRATES)
PACKAGES = ["aft-tokenizer", "aft-secret-rules", "aft-store", "aft-base", "aft-compress", "aft-net", "aft-db", "aft-parse", "aft-documents", *AREA_AND_UPPER_CRATES, "agent-file-tools"]


class CratesPublicationTests(unittest.TestCase):
    def workflow(self, name):
        return parser.parse_workflow(str(ROOT / ".github/workflows" / name))

    def test_github_keeps_both_gates_without_waiting_on_crates(self):
        jobs = self.workflow("release.yml")["jobs"]
        # The builds, signatures and shipped tests are those of the tested run.
        prerequisites = {"gate", "tested-run"}
        for name in ("publish-crates", "github-release"):
            with self.subTest(job=name):
                self.assertEqual(set(jobs[name]["needs"]), prerequisites)
                for need in prerequisites - {"gate"}:
                    self.assertIn(f"needs.{need}.result == 'success' && ", jobs[name]["if"])
                self.assertIn("(github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && "
                              "needs.gate.result == 'success')", jobs[name]["if"])
                self.assertNotIn("continue-on-error", jobs[name])

    def test_retry_has_only_crates_and_uses_the_requested_tag_source(self):
        workflow = self.workflow("crates-retry.yml")
        self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
        tag = workflow["on"]["workflow_dispatch"]["inputs"]["tag"]
        self.assertEqual(tag["required"], "true")
        self.assertEqual(tag["type"], "string")
        self.assertEqual(set(workflow["jobs"]), {"publish-crates"})
        job = workflow["jobs"]["publish-crates"]
        self.assertNotIn("needs", job)
        self.assertNotIn("continue-on-error", job)
        self.assertEqual(job["env"]["RETRY_TAG"], "${{ inputs.tag }}")
        steps = job["steps"]
        checkouts = [step for step in steps if step.get("uses") == "actions/checkout@v5"]
        self.assertEqual(checkouts[0]["with"], {"path": "automation"})
        self.assertEqual(checkouts[1]["with"], {"ref": "refs/tags/${{ inputs.tag }}", "path": "release-source"})
        guard = next(step for step in steps if step.get("name") == "Require an existing published GitHub release")
        self.assertLess(steps.index(guard), steps.index(checkouts[1]))
        publish = steps[-1]
        self.assertEqual(publish["working-directory"], "release-source")
        self.assertEqual(publish["run"], 'bash ../automation/scripts/publish-crates.sh "$RETRY_TAG"')
        self.assertEqual(publish["env"]["CARGO_REGISTRY_TOKEN"], "${{ secrets.CARGO_REGISTRY_TOKEN }}")
        for action in ("actions/setup-node@v5", "dtolnay/rust-toolchain@1.100.1"):
            self.assertTrue(any(step.get("uses") == action for step in steps))

    def fixture(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        return tempfile.TemporaryDirectory(prefix="crates-publication-", dir=scratch)

    def stub(self, root, name, source):
        path = root / "bin" / name
        path.parent.mkdir(exist_ok=True)
        path.write_text(f"#!{sys.executable}\n" + source)
        path.chmod(0o755)

    def run_publish(self, *, already=(), fail="", mismatch=False, tag="v1.2.3",
                    split_crates=SPLIT_CRATES, missing=(), extra_manifests=(), rate_limited="",
                    stale_index="", stale_times=0):
        with self.fixture() as directory:
            root = Path(directory)
            manifests = dict(extra_manifests)
            upper = '[package]\nname = "agent-file-tools"\nversion = "0.0.0"\n[dependencies]\n'
            for crate in split_crates:
                upper += f'{crate} = {{ path = "../{crate}", version = "=0.0.0" }}\n'
                if crate not in missing:
                    manifests[f"crates/{crate}/Cargo.toml"] = f'[package]\nname = "{crate}"\nversion = "0.0.0"\n'
            manifests["crates/aft/Cargo.toml"] = upper
            for name, contents in manifests.items():
                manifest = root / name
                manifest.parent.mkdir(parents=True, exist_ok=True)
                manifest.write_text(contents)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(["git", "add", "--", *manifests], cwd=root, check=True)
            self.stub(root, "node", '''import os, pathlib, sys
assert sys.argv[1:] == ["scripts/version-sync.mjs", "--from-tag"]
with pathlib.Path("events").open("a") as log:
    log.write('["version-sync"]\\n')
version = "9.9.9" if os.environ["MISMATCH"] else os.environ["GITHUB_REF_NAME"][1:]
manifest = pathlib.Path("crates/aft/Cargo.toml")
manifest.write_text(manifest.read_text().replace('version = "0.0.0"', f'version = "{version}"', 1))
''')
            self.stub(root, "cargo", '''import json, os, pathlib, sys
args = sys.argv[1:]
with pathlib.Path("events").open("a") as log:
    log.write(json.dumps(args) + "\\n")
package = args[args.index("--package") + 1]
if package in json.loads(os.environ["ALREADY"]):
    print("already exists")
    sys.exit(1)
limited = pathlib.Path("rate-limited-once")
if package == os.environ["RATE_LIMITED"] and "--dry-run" not in args and not limited.exists():
    limited.write_text("")
    print("the remote server responded with an error (status 429 Too Many Requests): You have published "
          "too many new crates in a short period of time. Please try again after Fri, 04 Dec 2026 03:31:22 GMT "
          "and see https://crates.io/docs/rate-limits for more details.", file=sys.stderr)
    sys.exit(101)
stale = pathlib.Path("stale-index")
if package == os.environ["STALE_INDEX"] and "--dry-run" not in args:
    seen = len(stale.read_text()) if stale.exists() else 0
    if seen < int(os.environ["STALE_TIMES"]):
        stale.write_text("x" * (seen + 1))
        version = os.environ["TAG"][1:]
        print("error: failed to prepare local package for uploading\\n\\nCaused by:\\n"
              f'  failed to select a version for the requirement `aft-subc = "={version}"`\\n'
              "  candidate versions found which didn't match: 0.79.0, 0.78.0, 0.77.7, ...", file=sys.stderr)
        sys.exit(101)
if package == os.environ["FAIL"]:
    print("crates.io refused the package", file=sys.stderr)
    sys.exit(23)
''')
            self.stub(root, "sleep", '''import pathlib, sys
assert sys.argv[1:] == ["30"]
with pathlib.Path("events").open("a") as log:
    log.write('["sleep", "30"]\\n')
''')
            result = subprocess.run(
                ["bash", str(ROOT / "scripts/publish-crates.sh"), tag], cwd=root,
                env={**os.environ, "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
                     "ALREADY": json.dumps(already), "FAIL": fail, "RATE_LIMITED": rate_limited, "STALE_INDEX": stale_index,
                     "STALE_TIMES": str(stale_times), "TAG": tag, "MISMATCH": "1" if mismatch else ""},
                capture_output=True, text=True,
            )
            events = root / "events"
            return result, [json.loads(line) for line in events.read_text().splitlines()] if events.exists() else []

    def publish_trace(self, packages, already=()):
        events = [["version-sync"]]
        for name in packages:
            if name not in ("aft-tokenizer", "aft-secret-rules", "aft-store"):
                events.append(["sleep", "30"])
            events.append(["publish", "--package", name])
            if name in already:
                events.append(["publish", "--package", name, "--dry-run"])
        return events

    def test_partial_publish_skips_existing_crates_and_continues_in_order(self):
        already = (*PACKAGES[:2], "aft-edit", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-engine", "aft-tools")
        result, events = self.run_publish(already=already)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace(PACKAGES, already=already))

    def test_all_existing_crates_are_a_successful_retry(self):
        result, events = self.run_publish(already=PACKAGES)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace(PACKAGES, already=PACKAGES))

    def test_pre_engine_tag_retries_without_engine(self):
        result, events = self.run_publish(tag="v0.67.0", split_crates=())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in SPLIT_CRATES]))

    def test_engine_only_tag_retries_without_tools_or_daemon(self):
        result, events = self.run_publish(tag="v0.68.0", split_crates=("aft-engine",))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in SPLIT_CRATES or name == "aft-engine"]))

    def test_pre_edit_tag_retries_without_edit(self):
        legacy_crates = SPLIT_CRATES[SPLIT_CRATES.index("aft-engine"):]
        result, events = self.run_publish(split_crates=legacy_crates)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in SPLIT_CRATES or name in legacy_crates]))

    def test_pre_index_tag_retries_without_index(self):
        result, events = self.run_publish(split_crates=("aft-edit", "aft-engine", "aft-tools", "aft-subc"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in ("aft-compress", "aft-net", "aft-documents", "aft-index", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install")]))

    def test_pre_inspect_tag_retries_without_inspect(self):
        result, events = self.run_publish(split_crates=("aft-edit", "aft-index", "aft-engine", "aft-tools", "aft-subc"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in ("aft-compress", "aft-net", "aft-documents", "aft-inspect", "aft-github", "aft-shell", "aft-lsp-install")]))

    def test_pre_github_tag_retries_without_github(self):
        legacy_crates = tuple(name for name in SPLIT_CRATES if name not in ("aft-documents", "aft-github", "aft-shell", "aft-lsp-install"))
        result, events = self.run_publish(split_crates=legacy_crates)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in SPLIT_CRATES or name in legacy_crates]))

    def test_pre_shell_tag_retries_without_shell(self):
        legacy_crates = tuple(name for name in SPLIT_CRATES if name not in ("aft-documents", "aft-shell", "aft-lsp-install"))
        result, events = self.run_publish(split_crates=legacy_crates)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in SPLIT_CRATES or name in legacy_crates]))

    def test_pre_lsp_installer_tag_retries_without_lsp_installer(self):
        legacy_crates = tuple(name for name in SPLIT_CRATES if name not in ("aft-documents", "aft-lsp-install"))
        result, events = self.run_publish(split_crates=legacy_crates)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name not in ("aft-documents", "aft-lsp-install")]))

    def test_pre_documents_tag_retries_without_documents(self):
        legacy_crates = tuple(name for name in SPLIT_CRATES if name != "aft-documents")
        result, events = self.run_publish(split_crates=legacy_crates)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace([name for name in PACKAGES if name != "aft-documents"]))

    def test_engine_tag_without_its_engine_manifest_cannot_publish(self):
        result, events = self.run_publish(tag="v0.68.0", split_crates=("aft-engine",), missing=("aft-engine",))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires aft-engine but is missing crates/aft-engine/Cargo.toml", result.stderr)
        self.assertEqual(events, [])

    def test_split_tag_missing_either_new_manifest_cannot_publish(self):
        for crate in ("aft-tools", "aft-subc", "aft-documents"):
            with self.subTest(crate=crate):
                result, events = self.run_publish(missing=(crate,))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"requires {crate} but is missing crates/{crate}/Cargo.toml", result.stderr)
                self.assertEqual(events, [])

    def test_missing_crate_declared_outside_facade_cannot_publish(self):
        declarations = (
            ("aft-net", "crates/aft-index/Cargo.toml", '''
[dependencies]
aft-net = { path = "../aft-net", version = "1.2.3" }
'''),
            ("aft-compress", "crates/aft-index/Cargo.toml", '''
[dependencies]
aft-compress = { path = "../aft-compress", version = "1.2.3" }
'''),
            ("aft-edit", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-edit = { path = "../aft-edit", version = "1.2.3" }
'''),
            ("aft-index", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-index = { path = "../aft-index", version = "1.2.3" }
'''),
            ("aft-inspect", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-inspect = { path = "../aft-inspect", version = "1.2.3" }
'''),
            ("aft-github", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-github = { path = "../aft-github", version = "1.2.3" }
'''),
            ("aft-shell", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-shell = { path = "../aft-shell", version = "1.2.3" }
'''),
            ("aft-lsp-install", "crates/aft-engine/Cargo.toml", '''
[dependencies]
aft-lsp-install = { path = "../aft-lsp-install", version = "1.2.3" }
'''),
            ("aft-tools", "Cargo.toml", '[workspace]\nmembers = ["crates/aft-tools"]\n'),
            ("aft-subc", "crates/aft-engine/Cargo.toml", '''
[target.'cfg(unix)'.dev-dependencies.daemon]
package = "aft-subc"
version = "1.2.3"
'''),
        )
        for crate, filename, contents in declarations:
            with self.subTest(crate=crate, filename=filename):
                result, events = self.run_publish(split_crates=(), extra_manifests=((filename, contents),))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"requires {crate} but is missing crates/{crate}/Cargo.toml", result.stderr)
                self.assertIn(f"declared in {filename}", result.stderr)
                self.assertEqual(events, [])

    def test_real_crates_refusal_stays_red_and_stops_publication(self):
        result, events = self.run_publish(fail="aft-secret-rules")
        self.assertEqual(result.returncode, 23)
        self.assertIn("crates.io refused", result.stderr)
        self.assertEqual(events, self.publish_trace(PACKAGES[:2], already=("aft-secret-rules",)))

    def test_new_crate_rate_limit_waits_and_publishes_the_same_crate_again(self):
        # The limit's retry time is in the past here, so the wait is the 30 s floor.
        result, events = self.run_publish(rate_limited="aft-engine")
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = self.publish_trace(PACKAGES)
        retry = expected.index(["publish", "--package", "aft-engine"]) + 1
        expected[retry:retry] = [
            ["publish", "--package", "aft-engine", "--dry-run"],
            ["sleep", "30"],
            ["publish", "--package", "aft-engine"],
        ]
        self.assertEqual(events, expected)

    def test_dependency_missing_in_a_slow_index_is_waited_for_with_a_limit(self):
        retry = [
            ["publish", "--package", "agent-file-tools", "--dry-run"],
            ["sleep", "30"],
            ["publish", "--package", "agent-file-tools"],
        ]
        result, events = self.run_publish(stale_index="agent-file-tools", stale_times=2)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, self.publish_trace(PACKAGES) + retry * 2)

        result, events = self.run_publish(stale_index="agent-file-tools", stale_times=99)
        self.assertEqual(result.returncode, 101)
        self.assertEqual(events, self.publish_trace(PACKAGES) + retry * 5 + retry[:1])

    def test_version_mismatch_or_non_tag_input_cannot_publish(self):
        for mismatch, tag in ((True, "v1.2.3"), (False, "main")):
            with self.subTest(mismatch=mismatch, tag=tag):
                result, events = self.run_publish(mismatch=mismatch, tag=tag)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(events, [["version-sync"]] if mismatch else [])

    def test_retry_refuses_absent_draft_or_invalid_release_before_publishing(self):
        job = self.workflow("crates-retry.yml")["jobs"]["publish-crates"]
        guard = next(step["run"] for step in job["steps"] if step.get("name") == "Require an existing published GitHub release")
        with self.fixture() as directory:
            root = Path(directory)
            self.stub(root, "gh", '''import os, sys
assert sys.argv[1:] == ["release", "view", "v1.2.3", "--json", "isDraft", "--jq", ".isDraft"]
print(os.environ["DRAFT"])
sys.exit(int(os.environ["GH_EXIT"]))
''')
            for tag, draft, code, success in (("v1.2.3", "false", "0", True),
                                             ("v1.2.3", "true", "0", False),
                                             ("v1.2.3", "", "1", False),
                                             ("main", "false", "0", False)):
                with self.subTest(tag=tag, draft=draft, code=code):
                    result = subprocess.run(
                        ["bash", "-e", "-c", guard], cwd=root, capture_output=True, text=True,
                        env={**os.environ, "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
                             "RETRY_TAG": tag, "DRAFT": draft, "GH_EXIT": code},
                    )
                    self.assertEqual(result.returncode == 0, success, result.stderr)

    def run_waiter(self, views):
        with self.fixture() as directory:
            root = Path(directory)
            self.stub(root, "gh", '''import json, os, pathlib, sys
args = sys.argv[1:]
if args[:2] == ["auth", "status"]:
    sys.exit(0)
if args[:2] == ["run", "cancel"]:
    pathlib.Path("cancelled").touch()
    sys.exit(0)
assert args[:2] == ["run", "view"], args
counter = pathlib.Path("views")
index = int(counter.read_text()) if counter.exists() else 0
views = json.loads(os.environ["VIEWS"])
print(json.dumps(views[min(index, len(views) - 1)]))
counter.write_text(str(index + 1))
''')
            self.stub(root, "sleep", "pass\n")
            result = subprocess.run(
                ["bash", str(ROOT / "scripts/wait-release.sh"), "v1.2.3", "--run-id", "123"],
                cwd=root, capture_output=True, text=True, timeout=10,
                env={**os.environ, "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
                     "VIEWS": json.dumps(views), "MAX_WAIT_SECONDS": "5", "OPERATOR_GH_FALLBACK_PATHS": ""},
            )
            return result, (root / "cancelled").exists(), int((root / "views").read_text())

    def release_view(self, *, completed=True, crates="failure", github: str | None = "success", gate="success"):
        def job(name, conclusion):
            return {"name": name, "status": "completed" if conclusion else "in_progress", "conclusion": conclusion}
        failed = any(value != "success" for value in (crates, github, gate))
        return {"status": "completed" if completed else "in_progress",
                "conclusion": ("failure" if failed else "success") if completed else None,
                "jobs": [job("CI gate (tests.yml green on this commit)", gate), job("Find the tested build", "success"),
                         job("Publish to crates.io", crates), job("Create GitHub Release", github)]}

    def test_waiter_allows_github_to_finish_after_crates_failure(self):
        for conclusion in ("failure", "timed_out", "cancelled", "action_required"):
            with self.subTest(conclusion=conclusion):
                result, cancelled, views = self.run_waiter([
                    self.release_view(completed=False, crates=conclusion, github=None),
                    self.release_view(crates=conclusion),
                ])
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertFalse(cancelled)
                self.assertEqual(views, 2)
                self.assertIn("crates.io publication failed; GitHub release published successfully", result.stdout)
                self.assertIn("gh workflow run crates-retry.yml --ref main -f tag=v1.2.3", result.stdout)

    def test_waiter_still_cancels_other_failures_even_if_crates_failed_first(self):
        result, cancelled, _ = self.run_waiter([
            self.release_view(completed=False, gate="failure", github=None),
            self.release_view(gate="failure", github="cancelled"),
        ])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertTrue(cancelled)
        self.assertIn("Job failed: CI gate", result.stdout)
        self.assertNotIn("published successfully", result.stdout)

    def test_waiter_does_not_claim_partial_success_without_a_github_release(self):
        for github in ("failure", "skipped"):
            with self.subTest(github=github):
                result, cancelled, _ = self.run_waiter([self.release_view(github=github)])
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertFalse(cancelled)
                self.assertIn("Release workflow failed", result.stdout)
                self.assertIn("Publish to crates.io", result.stdout)
                self.assertNotIn("published successfully", result.stdout)

    def test_a_green_workflow_without_each_required_job_is_not_a_release(self):
        for state in ("skipped", "missing"):
            for index in range(4):
                view = self.release_view(crates="success")
                name = view["jobs"][index]["name"]
                with self.subTest(state=state, job=name):
                    if state == "missing":
                        view["jobs"].pop(index)
                    else:
                        view["jobs"][index]["conclusion"] = state
                    result, cancelled, _ = self.run_waiter([view])
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    self.assertFalse(cancelled)
                    self.assertIn(f"{name}: {state}", result.stdout)

    def test_waiter_still_accepts_a_successful_release(self):
        result, cancelled, _ = self.run_waiter([self.release_view(crates="success")])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(cancelled)
        self.assertIn("Release workflow succeeded", result.stdout)


class CrateNoticeTests(unittest.TestCase):
    """The notices that the published crates and, through them, the installer ZIPs carry."""

    MIT = "Permission is hereby granted, free of charge, to any person obtaining a copy"
    # Crate, license text, copyright lines, and per source file the functions ported from that project.
    PORTS = (
        ("aft-edit", "oh-my-pi.txt", ("Copyright (c) 2025 Mario Zechner", "Copyright (c) 2025-2026 Can Bölük"), {
            "src/hashline/apply/repair.rs": (
                "repair_replacement_indentation", "repair_boundary_echoes", "find_boundary_echo",
                "find_one_sided_boundary_echo", "count_duplicate_leading", "count_duplicate_trailing",
                "leading_indent", "is_indent_deeper", "has_non_whitespace", "is_structural_closer",
            ),
            "src/hashline/apply/edits.rs": ("find_replacement_group",),
        }),
        ("aft-inspect", "fallow.txt", ("Copyright (c) 2026 Bart Waardenburg",), {
            "src/inspect/oxc_engine/facts.rs": (
                "resolve_pending_local_export_specifiers", "extract_declaration_exports", "extract_binding_pattern_names",
                "visit_import_declaration", "visit_export_named_declaration", "visit_export_default_declaration",
                "visit_export_all_declaration",
            ),
        }),
        ("aft-parse", "codegraph.txt", ("Copyright (c) 2026 Colby Mchenry",), {
            "src/callgraph_store/dispatch_type_hints.rs": (
                "infer_cpp_receiver_type_from_scope", "infer_cpp_receiver_type_from_line", "cpp_type_before_receiver",
                "normalize_cpp_type_name", "cpp_non_type_token",
            ),
        }),
        ("aft-parse", "opencode.txt", ("Copyright (c) 2025 opencode",), {
            "src/fuzzy_match.rs": ("normalize_unicode",),
            "src/line_matcher.rs": ("normalize_unicode", "try_match", "seek_sequence_tiered_checked"),
        }),
        ("aft-parse", "ast-grep.txt", ("Copyright (c) 2022 Herrington Darkholme",), {"src/ast_grep_lang.rs": ()}),
    )

    def packaged(self, crate):
        return set(subprocess.check_output(
            ["cargo", "package", "--locked", "--allow-dirty", "-p", crate, "--list"], cwd=ROOT, text=True,
        ).splitlines())

    def test_every_component_list_is_complete_and_ships_with_its_crate(self):
        # The rules that the release's notice generator applies to these lists.
        required = {"name", "version", "license", "source", "text_file"}
        lists = sorted((ROOT / "crates").glob("*/licenses/components.json"))
        self.assertTrue({crate for crate, *_ in self.PORTS} <= {path.parent.parent.name for path in lists})
        for path in lists:
            crate = path.parent.parent
            with self.subTest(crate=crate.name):
                entries = json.loads(path.read_text(encoding="utf-8"))
                for entry in entries:
                    self.assertEqual(set(entry), required)
                    self.assertTrue(all(isinstance(value, str) and value.strip() for value in entry.values()), entry)
                    self.assertRegex(entry["source"], "^https://")
                # Each text has an entry, and the generator refuses two entries of one name with different terms.
                texts = {file.name for file in path.parent.iterdir()} - {path.name}
                self.assertEqual({entry["text_file"] for entry in entries}, texts)
                self.assertEqual(len({(entry["name"], entry["version"]) for entry in entries}), len(entries))
                name = json.loads(subprocess.check_output(
                    ["cargo", "read-manifest", "--manifest-path", crate / "Cargo.toml"], cwd=ROOT, text=True,
                ))["name"]
                self.assertTrue({f"licenses/{file}" for file in (*texts, path.name)} <= self.packaged(name))

    def test_ported_functions_name_their_origin_and_the_notice_has_its_license(self):
        for crate, text_file, copyright_lines, sources in self.PORTS:
            root = ROOT / "crates" / crate
            with self.subTest(crate=crate, text=text_file):
                text = (root / "licenses" / text_file).read_text(encoding="utf-8")
                self.assertEqual([line for line in text.splitlines() if line.startswith("Copyright")], list(copyright_lines))
                self.assertIn(self.MIT, text)
                [entry] = [
                    entry for entry in json.loads((root / "licenses/components.json").read_text(encoding="utf-8"))
                    if entry["text_file"] == text_file
                ]
                for source, functions in sources.items():
                    lines = (root / source).read_text(encoding="utf-8").splitlines()
                    # The entry names the file, or the folder that holds the ported files.
                    self.assertTrue(source in entry["name"] or os.path.dirname(source) in entry["name"], entry["name"])
                    self.assertTrue(any(f"licenses/{text_file}" in line for line in lines), source)
                    for function in functions:
                        at = next(i for i, line in enumerate(lines) if f"fn {function}" in line)
                        comment = lines[at - 1]
                        self.assertIn("ported from", comment.lower(), f"{source}: {function}")
                        self.assertIn(f"licenses/{text_file}", comment, f"{source}: {function}")

    def test_published_index_crate_leaves_out_the_compiled_luau_grammar(self):
        files = self.packaged("aft-index")
        self.assertIn("src/luau/fixtures/symbols.luau", files)
        self.assertEqual([file for file in files if file.endswith(".wasm")], [])


if __name__ == "__main__":
    unittest.main()
