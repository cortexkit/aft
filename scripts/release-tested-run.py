#!/usr/bin/env python3
"""Find the one release.yml run whose files a release may publish.

A tag builds nothing. It publishes the files of a manual run of release.yml that
built, signed and tested the same source. The run was usually made on a branch
before its merge, so its commit differs from the tag's, but both hold the same
files, apart from a few that no program or package contains. This script finds that run or
says what is missing:

  - a manual run (workflow_dispatch) of release.yml in this repository, not in a
    fork, that finished with success;
  - its commit is the release's commit or an ancestor, with an equal Git tree
    except for the files in PUBLISHING_ONLY and the notes for the search gate;
  - it still has every file that publishing needs;
  - the shipped programs passed their service smoke and the upgrade from the
    previous public release on all three platforms;
  - no second run meets all of this: nobody could say which one was tested;
  - its program reports the release's version.

The caller needs Git, both commits in the checkout, and an authenticated gh.
It prints run_id and commit, and writes them to GITHUB_OUTPUT in a workflow.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

WORKFLOW = "release.yml"
INSTALLER_ASSETS = Path(__file__).with_name("release-installer-assets.py")
COMPATIBILITY_JOBS = tuple(f"Step from public release ({platform})" for platform in
                           ("linux-x64", "darwin-arm64", "windows-x64"))
COMPATIBILITY_STEPS = ("Download tested program", "Verify and unpack the publishing binary",
                       "Download the previous public installer", "Check upgrade and rollback over the previous installation")
SHIPPED_STEPS = ("Download shipped program", "Run shipped E2E suite", "Verify tested bytes are unchanged",
                 "Upload tested program")
REQUIRED_TEST_STEPS = {
    **dict.fromkeys(COMPATIBILITY_JOBS, COMPATIBILITY_STEPS),
    "Shipped E2E (Linux x64)": ("Verify shipped binary provenance", *SHIPPED_STEPS),
    "Shipped E2E (Windows x64)": ("Verify shipped binary provenance", *SHIPPED_STEPS),
    "Shipped E2E (macOS ARM64)": ("Verify signed binary provenance", "Verify signature and warm tested binary",
                                 "Verify hardened ONNX and Pulley loads", *SHIPPED_STEPS),
    "Build installer assets": ("Package alpha distribution zips", "Assemble and verify installer release assets",
                               "Upload installer assets"),
    "Rehearse release packaging": ("Set an unpublished rehearsal version", "Rehearse crates.io publishing",
                                   "Materialize crate archives for inspection", "Check packaged crate sizes",
                                   "Audit Linux glibc floor"),
}
# Files that only check or describe publishing, or fetch files between the jobs of
# a test run. They aren't part of any program or package, so a fix in them doesn't
# need a new build and new tests by people. Never add a file that a build reads, or
# one that prepares what is published.
PUBLISHING_ONLY = {
    "docs/governed-publication.md",
    "scripts/ci-download-artifact.py",
    "scripts/lib/test_ci_download_artifact.py",
    "scripts/lib/test_native_release_workflow.py",
    "scripts/lib/test_release_tested_run.py",
    "scripts/release-tested-run.py",
}
# Every pull request has to add its note for the search gate here. Only that gate
# reads them.
SEARCH_GATE_NOTES = "benchmarks/aft-search/slice-descriptors/"


class Refused(Exception):
    """No single run can be published. The message says why and what to do."""


def needed_artifacts(commit: str) -> list[str]:
    return [
        "installer-assets",
        f"tested-darwin-arm64-{commit}", f"signed-darwin-x64-{commit}",
        f"tested-win32-x64-{commit}", f"tested-linux-x64-{commit}",
        "linux-arm64-debug", "linux-x64-debug", "windows-arm64-pdb", "windows-x64-pdb",
    ]


def git(*args: str) -> str | None:
    """Git's answer, or None if it refuses: for example a commit this checkout lacks."""
    result = subprocess.run(["git", *args], capture_output=True, text=True)
    return result.stdout.strip() if result.returncode == 0 else None


def github_list(path: str, key: str) -> list[dict]:
    pages = json.loads(subprocess.check_output(["gh", "api", "--paginate", "--slurp", path], text=True))
    return [item for page in pages for item in page[key]]


def foreign(run: dict, repo: str) -> str | None:
    """Why this isn't a manual run of our release workflow, if it isn't one."""
    # GitHub can add "@<ref>" to the workflow's path.
    path = run["path"].split("@")[0]
    if path != f".github/workflows/{WORKFLOW}":
        return f"it ran {path}, not {WORKFLOW}"
    if run["event"] != "workflow_dispatch":
        return f"it was started by {run['event']}, not by hand"
    for source in (run.get("repository"), run.get("head_repository")):
        # A fork that is gone has no repository any more.
        name = (source or {}).get("full_name")
        if name != repo:
            return f"it belongs to {name or 'a deleted repository'}, not to {repo}"
    return None


def same_source(tested: str, commit: str) -> bool:
    # Git refuses if this checkout lacks one of the commits.
    changed = git("diff", "--name-only", "--no-renames", "-z", f"{tested}^{{tree}}", f"{commit}^{{tree}}")
    if changed is None or git("merge-base", "--is-ancestor", tested, commit) is None:
        return False
    return all(name in PUBLISHING_ONLY or name.startswith(SEARCH_GATE_NOTES)
               for name in changed.split("\0") if name)


def unusable(run: dict, repo: str) -> str | None:
    """Why the files of a run on the right source can't be published, if they can't."""
    if run["status"] != "completed":
        return f"it hasn't finished yet ({run['status']})"
    # A partial rerun may keep successful jobs from an earlier attempt. For each
    # platform use the newest execution, so a failed rerun cannot hide behind an old pass.
    jobs = github_list(f"repos/{repo}/actions/runs/{run['id']}/jobs?filter=all&per_page=100", "jobs")
    latest = {job["name"]: job for job in sorted(jobs, key=lambda job: job["id"])}
    problems = []
    for name, required in REQUIRED_TEST_STEPS.items():
        job = latest.get(name)
        if job is None:
            problems.append(f"{name}: missing")
        elif job["status"] != "completed" or job["conclusion"] != "success":
            problems.append(f"{name}: {job['conclusion'] or job['status']}")
        else:
            steps = job.get("steps", [])
            for step_name in required:
                matches = [step for step in steps if step["name"] == step_name]
                if len(matches) != 1:
                    problems.append(f"{name} / {step_name}: {'missing' if not matches else 'ambiguous'}")
                elif matches[0]["status"] != "completed" or matches[0]["conclusion"] != "success":
                    problems.append(f"{name} / {step_name}: {matches[0]['conclusion'] or matches[0]['status']}")
    if problems:
        return f"release tests not green ({'; '.join(problems)})"
    if run["conclusion"] != "success":
        return f"it ended with {run['conclusion']}"
    kept = {}
    # A rerun can upload a name again; the download takes the newest, so this does, too.
    for artifact in sorted(github_list(f"repos/{repo}/actions/runs/{run['id']}/artifacts?per_page=100", "artifacts"),
                           key=lambda artifact: artifact["id"]):
        kept[artifact["name"]] = artifact
    needed = needed_artifacts(run["head_sha"])
    missing = [name for name in needed if name not in kept]
    if missing:
        return f"it has no {', '.join(missing)}"
    expired = [name for name in needed if kept[name]["expired"]]
    if expired:
        return f"GitHub has deleted its expired files: {', '.join(expired)}"
    return None


def describe(run: dict) -> str:
    return f"run {run['id']} ({run['html_url']}, commit {run['head_sha'][:12]})"


def find(repo: str, commit: str) -> dict:
    start = (f"Start a build of exactly this source on a branch that holds it "
             f"(gh workflow run {WORKFLOW} --ref <branch>), wait until it succeeds, test its files, then try again.")
    runs = github_list(f"repos/{repo}/actions/workflows/{WORKFLOW}/runs?event=workflow_dispatch&per_page=100",
                       "workflow_runs")
    # The run that asks is itself a run on this source when it rehearses publishing.
    runs = sorted((run for run in runs if str(run["id"]) != os.environ.get("GITHUB_RUN_ID")),
                  key=lambda run: run["id"], reverse=True)
    usable, refused = [], []
    other = None
    for run in runs:
        if not same_source(run["head_sha"], commit):
            other = other or run
            continue
        reason = foreign(run, repo) or unusable(run, repo)
        if reason:
            refused.append(f"{describe(run)}: {reason}")
        else:
            usable.append(run)
    if len(usable) > 1:
        raise Refused(f"{len(usable)} runs built the source of {commit}: {'; '.join(map(describe, usable))}. "
                      "Nobody can tell which of them was tested. Delete the runs that weren't, then try again.")
    if usable:
        return usable[0]
    if refused:
        raise Refused(f"no run on the source of {commit} can be published. {'; '.join(refused)}. {start}")
    newest = f" The newest, {describe(other)}, has other files or isn't in this commit's history." if other else ""
    raise Refused(f"no manual run of {WORKFLOW} was made on the source of {commit}.{newest} {start}")


def check_version(repo: str, run: dict, tag: str) -> None:
    """Compare the version that the run's own manifest names with the release's."""
    with tempfile.TemporaryDirectory(prefix="aft-tested-run-") as folder:
        subprocess.run(["gh", "run", "download", str(run["id"]), "--repo", repo,
                        "--name", "installer-assets", "--dir", folder], stdout=sys.stderr, check=True)
        result = subprocess.run([sys.executable, str(INSTALLER_ASSETS), "check-version",
                                 str(Path(folder) / "release-manifest.json"), "--tag", tag],
                                capture_output=True, text=True)
    if result.returncode:
        raise Refused(f"{describe(run)} isn't a build of {tag}: {result.stderr.strip()}. "
                      "Set the version in the source first, build that, and use its version for the tag.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--commit", required=True, help="the commit that is released")
    parser.add_argument("--tag", required=True, help="the release tag, vX.Y.Z")
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY"), help="owner/name (default: GITHUB_REPOSITORY)")
    args = parser.parse_args()
    if not args.repo:
        parser.error("--repo or GITHUB_REPOSITORY is required")
    try:
        commit = git("rev-parse", "--verify", f"{args.commit}^{{commit}}")
        if commit is None:
            raise Refused(f"this checkout has no commit {args.commit}. Fetch it, then try again.")
        run = find(args.repo, commit)
        check_version(args.repo, run, args.tag)
    except Refused as error:
        message = str(error)
    except (KeyError, TypeError, ValueError, OSError, subprocess.CalledProcessError) as error:
        message = f"could not read the runs or download a file from GitHub: {error!r}. Nothing was published; try again."
    else:
        outputs = f"run_id={run['id']}\ncommit={run['head_sha']}\n"
        if os.environ.get("GITHUB_OUTPUT"):
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
                output.write(outputs)
        print(outputs, end="")
        print(f"release-tested-run: {args.tag} publishes the files of {describe(run)}", file=sys.stderr)
        return 0
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::error title=No tested build to publish::{message}")
    print(f"release-tested-run: REFUSED: {message}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
