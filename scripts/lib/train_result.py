#!/usr/bin/env python3
"""Find the green train run that already tested the files of a commit on main.

A train branch is tested with the full suite before its pull requests are merged
one by one. The last merge leaves main with the train's files except for one: the
search-quality descriptor that scripts/queue-train.sh writes for the train branch
and that never reaches main. Testing the same files again proves nothing new.

A train run counts only when all of these hold:

* it is a completed, successful push run of tests.yml on a `train/` branch of
  this repository;
* every directory listing of the two commits has the same hash, apart from that
  train's own descriptor file, which only the train may have;
* every required check that main skips concluded success as a job of that run.

`find` runs in tests.yml on a push to main. It names the run in the job summary and
writes its ID as a step output, or says why main has to run everything. Any doubt,
including a failed request, means a full run. `covers` runs in scripts/release-ci-gate.sh,
which repeats the whole search instead of trusting what main's run decided.

Both ask GitHub with `gh api`, so neither needs the train's commit in the clone.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
from itertools import count
import json
import os
from pathlib import Path
import subprocess
import sys


WORKFLOW = ".github/workflows/tests.yml"
DESCRIPTORS = ("benchmarks", "aft-search", "slice-descriptors")
REQUIRED_CHECKS = Path(".github/required-checks.txt")
# Hosted images and the services that tests talk to change, so an older result
# is not taken over for a new commit.
MAX_AGE = timedelta(hours=24)
# An entry has more than 10 kB, and gh wrappers that limit an answer to 1 MiB
# would refuse a page of 100.
RUNS_PER_PAGE = 50
JOBS_PER_PAGE = 40


class Unclear(Exception):
    """The answer can't be established, so everything has to run."""


def gh_api(endpoint: str) -> dict:
    # merge-pr.sh names the gh that it uses for every request.
    result = subprocess.run([os.environ.get("OPERATOR_GH", "gh"), "api", endpoint], capture_output=True, encoding="utf-8", timeout=60)
    if result.returncode:
        raise Unclear(f"GitHub did not answer {endpoint}: {result.stderr.strip()[:200]}")
    return json.loads(result.stdout)


def listing(api, repo: str, tree: str) -> dict[str, tuple]:
    """One directory as {name: (mode, type, hash)}; subdirectories are not opened."""
    answer = api(f"repos/{repo}/git/trees/{tree}")
    if answer.get("truncated") is not False:
        raise Unclear(f"GitHub shortened the listing of tree {tree}")
    return {entry["path"]: (entry["mode"], entry["type"], entry["sha"]) for entry in answer["tree"]}


def descriptor_name(branch: str) -> str:
    # The name that scripts/queue-train.sh gives the file.
    return branch.replace("/", "-") + ".json"


def difference(api, repo: str, commit: str, train_commit: str, branch: str) -> str | None:
    """Name the first difference that matters, or None when the files are the same."""
    ours, theirs = (api(f"repos/{repo}/git/commits/{sha}")["tree"]["sha"] for sha in (commit, train_commit))
    where = ""
    for step in (*DESCRIPTORS, None):
        if ours == theirs:
            return None
        our_files, their_files = listing(api, repo, ours), listing(api, repo, theirs)
        changed = sorted(name for name in our_files.keys() | their_files.keys()
                         if our_files.get(name) != their_files.get(name))
        allowed = descriptor_name(branch) if step is None else step
        others = [name for name in changed if name != allowed]
        if others:
            return where + others[0]
        if step is None:
            # The train's own file, and only on the train's side.
            return None if allowed not in our_files else where + allowed
        if any(side.get(step, ("", "", ""))[1] != "tree" for side in (our_files, their_files)):
            return where + step
        ours, theirs, where = our_files[step][2], their_files[step][2], f"{where}{step}/"
    raise AssertionError("unreachable")


def required_checks(path: Path = REQUIRED_CHECKS) -> list[str]:
    lines = (line.split("#", 1)[0].strip() for line in path.read_text(encoding="utf-8").splitlines())
    names = [line for line in lines if line]
    if not names:
        raise Unclear(f"{path} names no required check")
    return names


def job_results(api, repo: str, run_id: int) -> dict[str, set[str | None]]:
    results: dict[str, set[str | None]] = {}
    page = 1
    while True:
        jobs = api(f"repos/{repo}/actions/runs/{run_id}/jobs?per_page={JOBS_PER_PAGE}&page={page}")["jobs"]
        for job in jobs:
            results.setdefault(job["name"], set()).add(job["conclusion"])
        if len(jobs) < JOBS_PER_PAGE:
            return results
        page += 1


def not_proven(api, repo: str, run_id: int, checks: list[str]) -> str | None:
    """Name the first check that isn't a successful job of the run."""
    results = job_results(api, repo, run_id)
    return next((check for check in checks if results.get(check) != {"success"}), None)


def green_trains(repo: str, api, max_age: timedelta | None, now: datetime | None, say):
    """Successful test runs of this repository's train branches, the newest first."""
    now = now or datetime.now(timezone.utc)
    for page in count(1):
        runs = api(f"repos/{repo}/actions/workflows/{Path(WORKFLOW).name}/runs"
                   f"?event=push&per_page={RUNS_PER_PAGE}&page={page}")["workflow_runs"]
        for run in sorted(runs, key=lambda run: run["id"], reverse=True):
            # The request doesn't filter by status: after only the failed jobs of a
            # run were repeated, GitHub's `status=success` list can miss it for minutes.
            if not (run["event"] == "push" and run["status"] == "completed" and run["conclusion"] == "success"
                    and run["path"].split("@")[0] == WORKFLOW and run["head_branch"].startswith("train/")
                    and run["head_repository"]["full_name"] == repo):
                continue
            age = now - datetime.fromisoformat(run["updated_at"].replace("Z", "+00:00"))
            if max_age is not None and age > max_age:
                say(f"{label(run)}: finished more than {max_age.total_seconds() / 3600:.0f} hours ago")
                continue
            yield run
        # Live reuse can fall back to running the tests. A delayed release
        # needs to find proof even after newer runs have filled the first page.
        if max_age is not None or len(runs) < RUNS_PER_PAGE:
            return


def label(run: dict) -> str:
    return f"run {run['id']} of {run['head_branch']}"


def find(commit: str, repo: str, checks: list[str], api=gh_api, max_age: timedelta | None = MAX_AGE,
         now: datetime | None = None, say=print) -> dict | None:
    """The newest green train run that tested the files of `commit`, or None."""
    for run in green_trains(repo, api, max_age, now, say):
        other = difference(api, repo, commit, run["head_sha"], run["head_branch"])
        if other is not None:
            say(f"{label(run)}: tested other files, for example {other}")
            continue
        missing = not_proven(api, repo, run["id"], checks)
        if missing is not None:
            say(f"{label(run)}: same files, but '{missing}' did not succeed there")
            continue
        return run
    return None


def containing(head: str, repo: str, checks: list[str], api=gh_api, max_age: timedelta | None = MAX_AGE,
               now: datetime | None = None, say=print) -> dict | None:
    """The newest green train run whose branch holds the pull request head `head`, or None."""
    for run in green_trains(repo, api, max_age, now, say):
        # The second page leaves out the list of changed files, which can be long.
        compared = api(f"repos/{repo}/compare/{head}...{run['head_sha']}?per_page=1&page=2")
        if compared["behind_by"] != 0 or compared["merge_base_commit"]["sha"] != head:
            say(f"{label(run)}: does not hold {head[:10]}")
            continue
        missing = not_proven(api, repo, run["id"], checks)
        if missing is not None:
            say(f"{label(run)}: holds {head[:10]}, but '{missing}' did not succeed there")
            continue
        return run
    return None


def find_for_main(commit: str, repo: str, api=gh_api, now: datetime | None = None, say=print) -> dict | None:
    try:
        return find(commit, repo, required_checks(), api=api, now=now, say=say)
    except Exception as error:  # noqa: BLE001 - any doubt means a full run, never a red one
        say(f"Could not compare main with the trains: {type(error).__name__}: {error}")
        return None


def summary(commit: str, run: dict | None, reasons: list[str]) -> str:
    """The Markdown that main's run shows about this decision."""
    if run is None:
        return "\n".join(["### Full test run", "", f"No green train run tested exactly the files of `{commit[:10]}`.",
                          "", *(f"- {reason}" for reason in reasons), ""])
    return "\n".join([
        "### Test result taken over from the train", "",
        f"[Run {run['id']}]({run['html_url']}) of `{run['head_branch']}` tested commit `{run['head_sha'][:10]}`. "
        f"Its files are those of `{commit[:10]}`, apart from that train's own search descriptor. "
        "Every required check succeeded there, so the heavy jobs are skipped here.", ""])


def append(variable: str, text: str) -> None:
    with open(os.environ[variable], "a", encoding="utf-8") as output:
        print(text, file=output)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", choices=("find", "covers"))
    parser.add_argument("commit")
    parser.add_argument("repo")
    parser.add_argument("--check", action="append", default=[],
                        help="with covers: a required check that main's run skipped")
    args = parser.parse_args()
    if args.phase == "covers":
        if not args.check:
            parser.error("covers needs at least one --check")
        try:
            # A release may be tagged days after its commit landed.
            run = find(args.commit, args.repo, args.check, max_age=None,
                       say=lambda line: print(line, file=sys.stderr))
        except (Unclear, KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as error:
            print(f"{type(error).__name__}: {error}", file=sys.stderr)
            return 1
        if run is None:
            return 1
        print(run["html_url"])
        return 0
    reasons: list[str] = []
    run = find_for_main(args.commit, args.repo, say=reasons.append)
    print("\n".join(reasons))
    append("GITHUB_STEP_SUMMARY", summary(args.commit, run, reasons))
    if run is not None:
        print(f"Taking over the result of {run['html_url']}")
        append("GITHUB_OUTPUT", f"run_id={run['id']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
