"""Prepare, test, and fast-forward the exact trial merge for no-queue repositories."""

from importlib import import_module
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
from urllib.parse import urlencode

from merge_pr_gates import OID, api, check_message, pull, read_with_retries
from train_result import REQUIRED_CHECKS, not_proven

workflow_runs = import_module("legacy-ci-gate").workflow_runs


def checkout_identity():
    values = []
    for key in ("user.name", "user.email"):
        result = subprocess.run(["git", "config", key], text=True, capture_output=True)
        value = result.stdout.removesuffix("\n")
        if result.returncode or not value.strip():
            raise ValueError(f"missing Git identity ({key}); set user.name and user.email in the operator checkout")
        values.append(value)
    return values


class Trial:
    def __init__(self, path, repo, pr, head, base, check_prefix):
        self.path = Path(path).resolve()
        self.worktree = self.path / "worktree"
        self.repo = repo
        self.pr = pr
        self.head = head
        self.base = base
        self.base_ref = f"refs/heads/{base}"
        self.branch = f"{check_prefix}{pr}"
        self.check_ref = f"refs/heads/{self.branch}"
        self.remote = f"https://github.com/{repo}.git"
        self.state = self.path / "trial.json"
        if self.check_ref == self.base_ref:
            raise ValueError("trial CI branch cannot be the base branch")
        if not OID.fullmatch(head):
            raise ValueError("invalid pinned PR head")
        local_vars = subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True).splitlines()
        self.git_env = {key: value for key, value in os.environ.items() if key not in local_vars}

    def git(self, *args, cwd=None, raw=False):
        gh = shlex.quote(os.path.abspath(os.environ["OPERATOR_GH"]))
        # Use the real operator credential helper. Carry over the operator's
        # commit identity, not other local settings such as hooks.
        def run():
            return subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "credential.helper=",
                                   "-c", f"credential.helper=!{gh} auth git-credential", *args],
                                  cwd=cwd or self.path, env=self.git_env, capture_output=True)

        result = read_with_retries(run) if args[0] in ("fetch", "ls-remote") else run()
        if result.returncode:
            details = (result.stderr.strip() or result.stdout.strip()).decode(errors="replace")
            raise ValueError(f"git {args[0]} failed: {details}")
        output = result.stdout.decode()
        return output if raw else output.strip()

    def check_pull(self):
        info = pull(self.repo, self.pr, self.head)
        if info["base"]["ref"] != self.base or info["state"] != "open":
            raise ValueError(f"PR #{self.pr} was retargeted or closed while preparing the trial merge")
        # This path does not call GitHub's PR merge mutation, which rejects drafts.
        if info["draft"]:
            raise ValueError(f"PR #{self.pr} is a draft; mark it ready before testing a trial merge")

    @property
    def merge_message(self):
        return f"Merge pull request #{self.pr}"

    def commit_field(self, sha, fmt):
        return self.git("show", "--no-notes", "--no-show-signature", "--encoding=UTF-8", "-s",
                        f"--format=format:{fmt}", sha, raw=True)

    def require_parents(self, sha, label, *expected):
        parents = self.commit_field(sha, "%P")
        if parents != " ".join(expected):
            kind = "single parent" if len(expected) == 1 else "parents"
            raise ValueError(f"{label} {sha} has parents {parents or '(none)'}; expected {kind} {' '.join(expected)}")

    def require_identity(self, sha, label, email):
        author, _, committer = self.commit_field(sha, "%ae%n%ce").partition("\n")
        for role, value in (("author", author), ("committer", committer)):
            if value != email:
                raise ValueError(f"{label} {sha} {role} email {value!r} does not match operator user.email {email!r}")

    def fetch_commit(self, sha, label):
        try:
            self.git("fetch", "--quiet", "--no-tags", self.remote, sha)
        except ValueError as error:
            raise ValueError(f"could not fetch {label} {sha} from {self.repo}: {error}") from error
        if self.git("cat-file", "-t", sha) != "commit":
            raise ValueError(f"{label} {sha} does not name a commit")

    def verify_trial(self, sha, base, email, refuse_keywords, tree=None):
        self.require_parents(sha, "trial merge", base, self.head)
        if tree is None:
            try:
                tree = self.git("merge-tree", "--write-tree", base, self.head)
            except ValueError as error:
                raise ValueError(f"could not verify a clean merged tree for trial merge {sha}: {error}") from error
        actual = self.commit_field(sha, "%T")
        if actual != tree:
            raise ValueError(f"trial merge {sha} tree {actual} does not match fresh merge tree {tree}")
        message = self.commit_field(sha, "%B")
        if message != self.merge_message + "\n":
            raise ValueError(f"trial merge {sha} message does not match {self.merge_message!r}")
        if refuse_keywords == "true":
            check_message(message, f"trial merge {sha} message")
        self.require_identity(sha, "trial merge", email)
        return tree

    def verify_commits(self, commits, base, email, refuse_keywords):
        for sha in commits:
            self.fetch_commit(sha, "maintainer commit")
        parents = self.commit_field(commits[0], "%P").split()
        if len(parents) != 1:
            raise ValueError(f"maintainer commit {commits[0]} must have a single parent: "
                             f"the trial merge of base {base} and head {self.head}")
        trial = parents[0]
        tree = self.verify_trial(trial, base, email, refuse_keywords)
        parent = trial
        for sha in commits:
            self.require_parents(sha, "maintainer commit", parent)
            self.require_identity(sha, "maintainer commit", email)
            if refuse_keywords == "true":
                check_message(self.commit_field(sha, "%B"), f"maintainer commit {sha}")
            parent = sha
        return trial, tree

    def verify_check_branch(self, sha, base, email, refuse_keywords, tree=None):
        try:
            self.fetch_commit(sha, "check branch tip")
            self.verify_trial(sha, base, email, refuse_keywords, tree)
        except ValueError as error:
            raise ValueError(f"check branch {self.branch} does not point at a verified trial: {error}") from error

    def create_trial(self, base, refuse_keywords):
        self.git("worktree", "add", "--quiet", "--detach", str(self.worktree), base)
        self.git("merge", "--no-ff", "--no-edit", "-m", self.merge_message, self.head,
                 cwd=self.worktree)
        sha = self.git("rev-parse", "HEAD", cwd=self.worktree)
        self.require_parents(sha, "trial merge", base, self.head)
        if refuse_keywords == "true":
            check_message(self.commit_field(sha, "%B"), f"PR #{self.pr} trial merge message")
        return sha

    def prepare(self, refuse_keywords, prepare_only, *commits):
        commits = [sha.lower() for sha in commits]
        if any(not OID.fullmatch(sha) for sha in commits):
            raise ValueError("--with-commit requires a full 40-hex SHA")
        self.check_pull()
        name, email = checkout_identity()
        self.git_env.update(GIT_AUTHOR_NAME=name, GIT_AUTHOR_EMAIL=email,
                            GIT_COMMITTER_NAME=name, GIT_COMMITTER_EMAIL=email)
        self.git("init", "--quiet")
        self.git("fetch", "--quiet", "--no-tags", self.remote,
                 f"{self.base_ref}:refs/merge-pr/base", f"refs/pull/{self.pr}/head:refs/merge-pr/head")
        base = self.git("rev-parse", "refs/merge-pr/base")
        if self.git("rev-parse", "refs/merge-pr/head") != self.head:
            raise ValueError(f"PR head changed since {self.head} was pinned for admission; not overridable")
        keep = prepare_only == "1"
        check_tip = self.remote_ref(self.check_ref) if commits or keep else ""
        if commits:
            trial, tree = self.verify_commits(commits, base, email, refuse_keywords)
            if check_tip and check_tip != trial:
                self.verify_check_branch(check_tip, base, email, refuse_keywords, tree)
        elif check_tip:
            self.verify_check_branch(check_tip, base, email, refuse_keywords)
            trial = check_tip
        else:
            trial = self.create_trial(base, refuse_keywords)
        sha = commits[-1] if commits else trial
        self.check_pull()
        result = self.git("push", "--porcelain", f"--force-with-lease={self.check_ref}:{check_tip}",
                          self.remote, f"{sha}:{self.check_ref}")
        # Git can report an up-to-date push without checking the lease. Accept
        # that only when leaving the prepared trial at its already verified SHA.
        expected = ("=\t",) if check_tip == sha else (" \t", "+\t") if check_tip else ("*\t",)
        if not any(line.startswith(expected) for line in result.splitlines()):
            raise ValueError(f"could not update trial CI branch {self.branch} as expected; it may have changed")
        if not keep:
            self.state.write_text(json.dumps({"base": base, "trial": trial, "sha": sha, "commits": commits}))
        description = f"maintainer tip {sha} on trial merge {trial}" if commits else f"trial merge {trial}"
        print(f"merge-pr: pushed {description} to {self.branch} for PR #{self.pr}", flush=True)

    def check_ci(self, required_workflows):
        self.check_pull()
        state = json.loads(self.state.read_text())
        sha = state["sha"]
        if self.remote_base() != state["base"]:
            raise ValueError(f"base branch '{self.base}' moved while testing trial merge {sha}")
        query = urlencode({"head_sha": sha, "branch": self.branch, "event": "push", "per_page": 100})
        runs = workflow_runs(api(f"repos/{self.repo}/actions/runs?{query}", "--paginate", "--slurp"), sha)
        required = json.loads(required_workflows)
        checks = self.required_test_jobs(sha) if "Tests" in required else []
        passed = set()
        waiting = set()
        for run in runs:
            if run["event"] != "push" or run["head_branch"] != self.branch:
                raise ValueError(f"workflow run {run['id']} was not triggered by a push to {self.branch}")
            if run["name"] not in required:
                continue
            if run["status"] != "completed":
                waiting.add(run["name"])
            elif run["conclusion"] != "success":
                raise ValueError(f"trial merge workflow {run['name']!r} run {run['id']} concluded {run['conclusion']!r}")
            else:
                # GitHub can call a workflow successful even when jobs were skipped.
                if run["name"] == "Tests" and checks:
                    missing = not_proven(api, self.repo, run["id"], checks)
                    if missing is not None:
                        raise ValueError(f"trial merge Tests run {run['id']}: required job {missing!r} did not succeed")
                passed.add(run["name"])
        waiting.update(set(required) - passed)
        if waiting:
            print(f"merge-pr: waiting for trial merge CI on {sha}: {', '.join(sorted(waiting))}", file=sys.stderr)
            return 8
        return 0

    def required_test_jobs(self, sha):
        if not self.git("ls-tree", "--name-only", sha, "--", str(REQUIRED_CHECKS)):
            if self.repo.lower() == "cortexkit/aft":
                raise ValueError(f"trial merge {sha} is missing {REQUIRED_CHECKS}")
            return []
        text = self.git("show", f"{sha}:{REQUIRED_CHECKS}")
        checks = [name for line in text.splitlines() if (name := line.partition("#")[0].strip())]
        if not checks:
            raise ValueError(f"trial merge {sha}: {REQUIRED_CHECKS} names no required jobs")
        return checks

    def remote_ref(self, ref):
        return self.git("ls-remote", "--refs", self.remote, ref).partition("\t")[0]

    def remote_base(self):
        return self.remote_ref(self.base_ref)

    def submit(self):
        state = json.loads(self.state.read_text())
        base, sha = state["base"], state["sha"]
        trial, commits = state["trial"], state["commits"]
        self.require_parents(trial, "trial merge", base, self.head)
        if commits:
            self.require_parents(commits[0], "maintainer commit", trial)
        # Git cannot lease GitHub's read-only PR head ref. Check the head as the
        # last API read; use an exact lease to close the race on the writable base.
        if self.remote_base() != base:
            raise ValueError(f"base branch '{self.base}' moved while testing trial merge {sha}")
        self.check_pull()
        self.git("push", f"--force-with-lease={self.base_ref}:{base}", self.remote, f"{sha}:{self.base_ref}")
        description = f"tip {sha}; maintainer commits: {', '.join(commits)}" if commits else f"trial merge {sha}"
        print(f"merge-pr: fast-forwarded {self.repo}:{self.base} to tested {description}")

    def cleanup(self):
        if self.state.exists():
            sha = json.loads(self.state.read_text())["sha"]
            # Do not delete the ref if another operator replaced our trial.
            self.git("push", f"--force-with-lease={self.check_ref}:{sha}", self.remote, f":{self.check_ref}")


def main(args):
    command, path, repo, pr, head, base, prefix, *params = args
    try:
        trial = Trial(path, repo, pr, head, base, prefix)
        return getattr(trial, command)(*params) or 0
    except (ValueError, KeyError, TypeError, OSError, subprocess.CalledProcessError) as error:
        prefix = "WARNING - could not delete trial CI branch" if command == "cleanup" else "REFUSED"
        print(f"merge-pr: {prefix} - {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
