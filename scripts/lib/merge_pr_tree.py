"""Prepare, test, and fast-forward the exact trial merge for no-queue repositories."""

from importlib import import_module
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
from urllib.parse import urlencode

from merge_pr_gates import OID, api, check_message, pull

workflow_runs = import_module("legacy-ci-gate").workflow_runs


def checkout_identity_args():
    args = []
    for key in ("user.name", "user.email"):
        result = subprocess.run(["git", "config", key], text=True, capture_output=True)
        value = result.stdout.removesuffix("\n")
        if result.returncode or not value.strip():
            raise ValueError(f"missing Git identity ({key}); set user.name and user.email in the operator checkout")
        args.extend(("-c", f"{key}={value}"))
    return args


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
        self.identity_args = []
        if self.check_ref == self.base_ref:
            raise ValueError("trial CI branch cannot be the base branch")
        if not OID.fullmatch(head):
            raise ValueError("invalid pinned PR head")
        local_vars = subprocess.check_output(["git", "rev-parse", "--local-env-vars"], text=True).splitlines()
        self.git_env = {key: value for key, value in os.environ.items() if key not in local_vars}

    def git(self, *args, cwd=None):
        gh = shlex.quote(os.path.abspath(os.environ["OPERATOR_GH"]))
        # Use the real operator credential helper. Carry over the operator's
        # commit identity, not other local settings such as hooks.
        result = subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "credential.helper=",
                                 "-c", f"credential.helper=!{gh} auth git-credential", *self.identity_args, *args],
                                cwd=cwd or self.path, env=self.git_env, text=True, capture_output=True)
        if result.returncode:
            raise ValueError(f"git {args[0]} failed: {result.stderr.strip() or result.stdout.strip()}")
        return result.stdout.strip()

    def check_pull(self):
        info = pull(self.repo, self.pr, self.head)
        if info["base"]["ref"] != self.base or info["state"] != "open":
            raise ValueError(f"PR #{self.pr} was retargeted or closed while preparing the trial merge")
        # This path does not call GitHub's PR merge mutation, which rejects drafts.
        if info["draft"]:
            raise ValueError(f"PR #{self.pr} is a draft; mark it ready before testing a trial merge")

    def prepare(self, refuse_keywords):
        self.check_pull()
        self.identity_args = checkout_identity_args()
        self.git("init", "--quiet")
        self.git("fetch", "--quiet", "--no-tags", self.remote,
                 f"{self.base_ref}:refs/merge-pr/base", f"refs/pull/{self.pr}/head:refs/merge-pr/head")
        base = self.git("rev-parse", "refs/merge-pr/base")
        if self.git("rev-parse", "refs/merge-pr/head") != self.head:
            raise ValueError(f"PR head changed since {self.head} was pinned for admission; not overridable")
        self.git("worktree", "add", "--quiet", "--detach", str(self.worktree), base)
        self.git("merge", "--no-ff", "--no-edit", "-m", f"Merge pull request #{self.pr}", self.head,
                 cwd=self.worktree)
        sha = self.git("rev-parse", "HEAD", cwd=self.worktree)
        if self.git("show", "-s", "--format=%P", sha) != f"{base} {self.head}":
            raise ValueError(f"trial merge for PR #{self.pr} does not have the pinned base and head as parents")
        if refuse_keywords == "true":
            check_message(self.git("show", "-s", "--format=%B", sha), f"PR #{self.pr} trial merge message")
        self.check_pull()
        result = self.git("push", "--porcelain", f"--force-with-lease={self.check_ref}:",
                          self.remote, f"{sha}:{self.check_ref}")
        if not any(line.startswith("*\t") for line in result.splitlines()):
            raise ValueError(f"could not create trial CI branch {self.branch}; it may already exist")
        self.state.write_text(json.dumps({"base": base, "sha": sha}))
        print(f"merge-pr: pushed trial merge {sha} to {self.branch} for PR #{self.pr}", flush=True)

    def check_ci(self, required_workflows):
        self.check_pull()
        state = json.loads(self.state.read_text())
        sha = state["sha"]
        if self.remote_base() != state["base"]:
            raise ValueError(f"base branch '{self.base}' moved while testing trial merge {sha}")
        query = urlencode({"head_sha": sha, "branch": self.branch, "event": "push", "per_page": 100})
        runs = workflow_runs(api(f"repos/{self.repo}/actions/runs?{query}", "--paginate", "--slurp"), sha)
        required = json.loads(required_workflows)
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
                passed.add(run["name"])
        waiting.update(set(required) - passed)
        if waiting:
            print(f"merge-pr: waiting for trial merge CI on {sha}: {', '.join(sorted(waiting))}", file=sys.stderr)
            return 8
        return 0

    def remote_base(self):
        return self.git("ls-remote", "--refs", self.remote, self.base_ref).partition("\t")[0]

    def submit(self):
        state = json.loads(self.state.read_text())
        base, sha = state["base"], state["sha"]
        # Git cannot lease GitHub's read-only PR head ref. Check the head as the
        # last API read; use an exact lease to close the race on the writable base.
        if self.remote_base() != base:
            raise ValueError(f"base branch '{self.base}' moved while testing trial merge {sha}")
        self.check_pull()
        if self.git("show", "-s", "--format=%P", sha) != f"{base} {self.head}":
            raise ValueError("refusing to push a trial commit that does not fast-forward the pinned base")
        self.git("push", f"--force-with-lease={self.base_ref}:{base}", self.remote, f"{sha}:{self.base_ref}")
        print(f"merge-pr: fast-forwarded {self.repo}:{self.base} to tested trial merge {sha}")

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
