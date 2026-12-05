#!/usr/bin/env python3
"""Identity guards inspect real commits, with branch-specific attribution."""

from __future__ import annotations

import json
from importlib import import_module
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
COAUTHOR = "Co-authored-by: alfonso-aft <289616620+alfonso-aft@users.noreply.github.com>"
OWNER = "94532+ualtinok@users.noreply.github.com"
CONTRIBUTOR = "contributor@public.invalid"
OTHER_PRIVATE = "other@private.invalid"
REPOSITORY = "cortexkit/aft"


class LandingIdentityTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="aft-identity-")
        self.addCleanup(self.temp.cleanup)
        self.repo = Path(self.temp.name)
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith("GIT_CONFIG_") and not key.startswith("GIT_AUTHOR_")
                    and not key.startswith("GIT_COMMITTER_")}
        self.git("init", "-qb", "main")
        self.git("config", "user.name", "ualtinok")
        self.git("config", "user.email", OWNER)
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "core.hooksPath", "/dev/null")
        self.git("commit", "--allow-empty", "-qm", "base")
        self.base = self.git("rev-parse", "HEAD")

    def git(self, *args: str, env: dict | None = None) -> str:
        return subprocess.check_output(["git", *args], cwd=self.repo,
                                       env=env or self.env, text=True).strip()

    def commit(self, message: str = "manual", *, author: str = OWNER,
               committer: str = OWNER, name: str = "ualtinok") -> str:
        env = {**self.env, "GIT_AUTHOR_EMAIL": author, "GIT_COMMITTER_EMAIL": committer,
               "GIT_AUTHOR_NAME": name, "GIT_COMMITTER_NAME": "ualtinok"}
        self.git("commit", "--allow-empty", "-qm", message, env=env)
        return self.git("rev-parse", "HEAD")

    def check(self, branch: str = "feature/manual") -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, str(ROOT / "scripts/landing-policy.py"),
                               "--base", self.base, "--head", self.git("rev-parse", "HEAD"),
                               "--branch", branch], cwd=self.repo, env=self.env,
                              text=True, capture_output=True, check=False)

    def event_check(self, event: str, payload: dict, repo: Path, env: dict) -> subprocess.CompletedProcess:
        event_path = repo / "policy-event.json"
        event_path.write_text(json.dumps(payload))
        return subprocess.run([sys.executable, str(ROOT / "scripts/landing-policy.py"),
                               "--event", event, "--event-path", str(event_path)],
                              cwd=repo, env=env, capture_output=True, text=True)

    def fake_gh(self, repo: Path, env: dict, pr: dict, commits: list[dict] | None) -> dict:
        (repo / ".policy-api.json").write_text(json.dumps({"pr": pr, "commits": commits}))
        bin_dir = repo / ".policy-bin"
        bin_dir.mkdir()
        gh = bin_dir / "gh"
        gh.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys\n"
            "fixture = json.loads(pathlib.Path('.policy-api.json').read_text())\n"
            "pr = fixture['pr']\n"
            "base_repo = pr['base']['repo']['full_name']\n"
            "head = pr['head']['sha']\n"
            "number = pr['number']\n"
            "if sys.argv[1:] == ['api', f'repos/{base_repo}/commits/{head}/pulls?per_page=100']:\n"
            "    print(json.dumps([pr]))\n"
            "elif sys.argv[1:] == ['api', '--paginate', '--slurp', f'repos/{base_repo}/pulls/{number}/commits?per_page=100']:\n"
            "    if fixture['commits'] is None:\n"
            f"        sys.exit('gh: lookup failed for {OTHER_PRIVATE} (HTTP 503)')\n"
            "    print(json.dumps([fixture['commits']]))\n"
            "else:\n"
            "    raise AssertionError(sys.argv)\n"
        )
        gh.chmod(0o755)
        return {**env, "PATH": str(bin_dir) + os.pathsep + env["PATH"]}

    def pr_check(self, commits: list[dict] | None, *, fork: bool = True,
                 branch: str = "feature/manual") -> subprocess.CompletedProcess:
        pr = {"number": 17, "user": {"login": "contributor"},
              "base": {"sha": self.base, "repo": {"full_name": REPOSITORY}},
              "head": {"sha": self.git("rev-parse", "HEAD"), "ref": branch,
                       "repo": {"full_name": "contributor/aft" if fork else REPOSITORY}}}
        return self.event_check("pull_request", {"pull_request": pr}, self.repo,
                                self.fake_gh(self.repo, self.env, pr, commits))

    def github_commit(self, sha: str, login: str | None, committer: str = "ualtinok") -> dict:
        return {"sha": sha, "author": {"login": login} if login else None,
                "committer": {"login": committer}}

    def test_owner_land_commit_without_trailer_is_refused(self) -> None:
        self.commit()
        result = self.check("land/owner")
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing alfonso-aft", result.stderr)

    def test_same_owner_commit_off_land_is_exempt(self) -> None:
        self.commit()
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 original commits checked", result.stdout)

    def test_bot_author_without_trailer_is_refused_on_any_branch(self) -> None:
        self.commit(name="alfonso-aft", author="289616620+alfonso-aft@users.noreply.github.com")
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("missing alfonso-aft", result.stderr)

    def test_land_human_author_is_not_an_attribution_bypass(self) -> None:
        self.commit(name="Contributor", author="contributor@users.noreply.github.com")
        self.assertEqual(self.check("land/contributor").returncode, 1)

    def test_canonical_trailer_accepts_agent_delivery(self) -> None:
        self.commit("delivery\n\n" + COAUTHOR)
        self.assertEqual(self.check("land/accepted").returncode, 0)

    def test_private_author_email_is_refused_and_redacted(self) -> None:
        self.commit(author="owner@private.invalid")
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("author email must be GitHub noreply", result.stderr)
        self.assertNotIn("owner@private.invalid", result.stderr)

    def test_private_committer_email_is_refused(self) -> None:
        self.commit(committer="owner@private.invalid")
        result = self.check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("committer email must be GitHub noreply", result.stderr)

    def test_trailer_mentioned_in_body_is_not_attribution(self) -> None:
        self.commit("delivery\n\n" + COAUTHOR + "\n\nNot a trailer footer.")
        self.assertEqual(self.check("land/body").returncode, 1)

    def test_fork_pr_accepts_its_authors_public_emails(self) -> None:
        first = self.commit(author=CONTRIBUTOR, committer=CONTRIBUTOR, name="Contributor")
        second = self.commit("second", author="123+contributor@users.noreply.github.com",
                             committer=CONTRIBUTOR, name="Contributor")
        result = self.pr_check([self.github_commit(sha, "contributor", "contributor") for sha in (first, second)])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("2 original commits checked", result.stdout)

    def test_fork_pr_refuses_someone_elses_private_email(self) -> None:
        other = self.commit(author=OTHER_PRIVATE, committer=CONTRIBUTOR, name="Other")
        own = self.commit(author=CONTRIBUTOR, name="Contributor")
        result = self.pr_check([self.github_commit(other, "other", "contributor"), self.github_commit(own, "contributor")])
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{other}: author email must be GitHub noreply", result.stderr)
        self.assertNotIn(OTHER_PRIVATE, result.stderr)

    def test_same_repository_pr_refuses_its_authors_non_noreply_email(self) -> None:
        head = self.commit(author=CONTRIBUTOR, name="Contributor")
        result = self.pr_check([self.github_commit(head, "contributor")], fork=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{head}: author email must be GitHub noreply", result.stderr)

    def test_fork_pr_refuses_and_redacts_a_failed_author_lookup(self) -> None:
        head = self.commit(author=CONTRIBUTOR, name="Contributor")
        result = self.pr_check(None)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{head}: GitHub PR commit author lookup failed", result.stderr)
        self.assertNotIn("email must", result.stderr)
        self.assertNotIn(OTHER_PRIVATE, result.stderr)

    def test_fork_pr_refuses_when_github_does_not_attribute_the_commit(self) -> None:
        head = self.commit(author=CONTRIBUTOR, name="Contributor")
        result = self.pr_check([self.github_commit(head, None)])
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{head}: GitHub PR commit author lookup failed: missing GitHub author login", result.stderr)

    def test_fork_pr_email_exemption_still_requires_agent_trailer(self) -> None:
        head = self.commit(author=CONTRIBUTOR, name="Contributor")
        result = self.pr_check([self.github_commit(head, "contributor")], branch="land/contributor")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{head}: land/contributor agent commit missing alfonso-aft", result.stderr)

    def group_check(self, agent: bool = False, *, fork: bool = False,
                    event: str = "merge_group") -> subprocess.CompletedProcess:
        module_name = f"{__package__}.test_merge_queue_workflow" if __package__ else "test_merge_queue_workflow"
        fixture = import_module(module_name).MergeQueueDescriptorTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        fixture.git("config", "user.name", "Contributor" if fork else "ualtinok")
        fixture.git("config", "user.email", CONTRIBUTOR if fork else OWNER)
        fixture.member(1)
        original = next(iter(fixture.prs))
        pr = fixture.prs[original][0]
        if agent:
            pr["head"]["ref"] = "land/member-1"
        # Deliberately private synthetic metadata must not be mistaken for an
        # original PR commit's identity. Original member heads remain public.
        fixture.git("config", "user.email", "synthetic@private.invalid")
        fixture.git("-c", "core.hooksPath=/dev/null", "commit", "--amend", "--no-edit", "--author", "GitHub <synthetic@private.invalid>", "-q")
        (fixture.repo / ".fixture-prs.json").write_text(json.dumps(fixture.prs))
        env = fixture.env
        if fork:
            pr["head"]["repo"] = {"full_name": "contributor/aft"}
            pr["user"] = {"login": "contributor"}
            commits = fixture.git("rev-list", f"{fixture.base}..{original}").splitlines()
            authors = [self.github_commit(sha, "contributor", "contributor") for sha in commits]
            env = self.fake_gh(fixture.repo, env, pr, authors)
        head = fixture.git("rev-parse", "HEAD")
        payload: dict = {"repository": {"full_name": REPOSITORY}}
        if event == "merge_group":
            payload["merge_group"] = {"base_sha": fixture.base, "head_sha": head,
                                      "head_ref": "refs/heads/gh-readonly-queue/main/pr-1-fixture"}
        else:
            payload.update(ref="refs/heads/main", before=fixture.base, after=head)
        return self.event_check(event, payload, fixture.repo, env)

    def test_group_synthetic_author_is_excluded_from_original_identity_policy(self) -> None:
        result = self.group_check(agent=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("2 original commits checked", result.stdout)

    def test_group_member_land_branch_still_requires_original_trailers(self) -> None:
        result = self.group_check(agent=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("missing alfonso-aft", result.stderr)
        self.assertNotIn("email must", result.stderr)

    def test_fork_pr_author_exemption_survives_queue_and_main_push(self) -> None:
        for event in ("merge_group", "push"):
            with self.subTest(event=event):
                result = self.group_check(fork=True, event=event)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("2 original commits checked", result.stdout)

    def test_pr_event_checks_original_head_not_synthetic_merge(self) -> None:
        self.commit("delivery\n\n" + COAUTHOR)
        result = self.pr_check([], fork=False, branch="land/event")
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
