#!/usr/bin/env python3
"""Reject legacy merge admission unless the pinned head's workflow runs are green."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import sys


# Runs the macOS and Windows shards of the Rust tests on a pull request's head.
# A train runs the same shards, so the train script cancels this workflow for
# the heads it holds.
ADVISORY = ".github/workflows/rust-pr-advisory.yml"
# Builds the packages of a release. Started by hand on a pull request's head, it
# takes longer than the tests and says nothing about the merge.
RELEASE = ".github/workflows/release.yml"
UNFINISHED = {"queued", "in_progress", "waiting", "pending", "requested"}


def workflow_runs(pages: object, head: str) -> list[dict]:
    if not isinstance(pages, list) or not pages:
        raise ValueError("expected workflow-run pages")
    runs = []
    ids = set()
    total = None
    for page in pages:
        if not isinstance(page, dict) or not isinstance(page.get("workflow_runs"), list):
            raise ValueError("malformed workflow-run page")
        count = page.get("total_count")
        if type(count) is not int or count < 0:
            raise ValueError("missing or invalid workflow-run count")
        if total is None:
            total = count
        elif count != total:
            raise ValueError("workflow-run count changed during paging")
        # GitHub caps head_sha searches at 1,000 results.
        if count >= 1000:
            raise ValueError("workflow-run listing reached GitHub's search limit")
        for run in page["workflow_runs"]:
            if (not isinstance(run, dict) or run.get("head_sha") != head
                    or type(run.get("id")) is not int or run["id"] <= 0
                    or not isinstance(run.get("name"), str) or not run["name"]
                    or not isinstance(run.get("status"), str) or not run["status"]
                    or "conclusion" not in run
                    or (run["conclusion"] is not None and not isinstance(run["conclusion"], str))):
                raise ValueError("malformed workflow run or run from a different head")
            if run["id"] in ids:
                raise ValueError("duplicate workflow run across pages")
            ids.add(run["id"])
            runs.append(run)
    if len(runs) != total:
        raise ValueError(f"partial workflow-run listing ({len(runs)} of {total})")
    return runs


def _created_at(run: dict) -> datetime | None:
    raw = run.get("created_at")
    if not isinstance(raw, str) or not raw:
        return None
    try:
        stamp = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    if stamp.tzinfo is None:
        stamp = stamp.replace(tzinfo=timezone.utc)
    return stamp


def tested_by_a_train(runs: list[dict], head: str, repo: str | None) -> set[int]:
    """IDs of cancelled advisory runs whose tests a green train ran on this head."""
    cancelled = {run["id"] for run in runs if str(run.get("path", "")).split("@")[0] == ADVISORY
                 and run["status"] == "completed" and run["conclusion"] == "cancelled"}
    if not cancelled or repo is None:
        return set()
    try:
        # Imported here, so that a problem with it refuses such a run and nothing else.
        import train_result

        checks = train_result.required_checks(Path(__file__).resolve().parents[2] / train_result.REQUIRED_CHECKS)
        train = train_result.containing(head, repo, checks, say=lambda line: print(f"merge-pr: {line}", file=sys.stderr))
    except Exception as error:  # noqa: BLE001 - without an answer the cancelled run counts as not tested
        print(f"merge-pr: could not look for a train with {head}: {type(error).__name__}: {error}", file=sys.stderr)
        return set()
    if train is None:
        return set()
    print(f"merge-pr: {train['html_url']} of {train['head_branch']} tested {head} instead of the cancelled "
          "Rust PR advisory run", file=sys.stderr)
    return cancelled


def refusals(runs: list[dict], head: str, *, pending: list[str] | None = None,
             required_workflows: tuple[str, ...] = ("Tests",), covered: set[int] = frozenset()) -> list[str]:
    problems = []
    for required in required_workflows:
        if not any(run["name"] == required for run in runs):
            problems.append(f"no {required!r} workflow run found for head {head}")
    succeeded = {run["name"] for run in runs
                 if run["status"] == "completed" and run["conclusion"] == "success"}
    successes = {}
    for run in runs:
        if run["status"] == "completed" and run["conclusion"] == "success":
            stamp = _created_at(run)
            if stamp is not None:
                successes.setdefault(run["name"], []).append(stamp)
    for run in runs:
        if run["id"] in covered:
            continue
        name, status, conclusion = run["name"], run["status"], run["conclusion"]
        # The release gate waits for this run before a tag and checks its result.
        # One that has already failed can point to a fault in the head, so it counts here.
        if (str(run.get("path", "")).split("@")[0] == RELEASE and run.get("event") == "workflow_dispatch"
                and status in UNFINISHED):
            continue
        if status == "completed" and (conclusion in ("success", "skipped")
                                      or (conclusion == "cancelled" and name in succeeded)):
            continue
        if status == "completed" and conclusion == "startup_failure":
            # A startup_failure run never started any step (GitHub rejected
            # the workflow before running it), so it carries no signal about
            # the head. It is safe to ignore only when superseded: a run of
            # the same workflow name on the same head, created after it,
            # completed with success, proving the check on that head. A
            # missing or malformed created_at fails closed and still refuses.
            stamp = _created_at(run)
            if stamp is not None and any(later > stamp for later in successes.get(name, [])):
                continue
        problem = f"workflow {name!r} run {run['id']}: status={status!r}, conclusion={conclusion!r}"
        if pending is not None and conclusion is None and status in UNFINISHED:
            pending.append(problem)
        else:
            problems.append(problem)
    return problems


def main(head: str, *, report_pending: bool = False, repo: str | None = None,
         required_workflows: tuple[str, ...] = ("Tests",)) -> int:
    pending: list[str] = []
    try:
        runs = workflow_runs(json.load(sys.stdin), head)
        problems = refusals(runs, head, pending=pending if report_pending else None,
                            required_workflows=required_workflows, covered=tested_by_a_train(runs, head, repo))
    except ValueError as error:
        target = f" in {repo}" if repo and repo.casefold() != "cortexkit/aft" else ""
        problems = [f"could not verify all workflow runs for head {head}: {error}{target}"]
    for problem in problems:
        print(f"merge-pr: REFUSED - {problem}", file=sys.stderr)
    if problems:
        return 1
    for problem in pending:
        print(f"merge-pr: still running - {problem}", file=sys.stderr)
    return 8 if pending else 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("head")
    parser.add_argument("--repo")
    parser.add_argument("--required-workflows", type=json.loads, default=["Tests"])
    parser.add_argument("--report-pending", action="store_true")
    args = parser.parse_args()
    sys.exit(main(args.head, repo=args.repo, required_workflows=tuple(args.required_workflows),
                  report_pending=args.report_pending))
