"""Read-only identity rules for original PR commits, never queue merge authors."""

from __future__ import annotations

from collections.abc import Callable
from functools import cache
from importlib import import_module
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))

# Agent delivery branches and the bot author are the attribution source of
# truth. The owner also commits by hand without the agent hook, so owner and
# other human authors are exempt off land/*, but never on an agent delivery PR.
AGENT_ATTRIBUTION_POLICY = {
    "branch_prefix": "land/",
    "bot_name": "alfonso-aft",
    "bot_email": "289616620+alfonso-aft@users.noreply.github.com",
    "coauthor": "alfonso-aft <289616620+alfonso-aft@users.noreply.github.com>",
}


def git(*args: str, input: str | None = None) -> str:
    return subprocess.check_output(["git", *args], input=input, text=True).strip()


def commits_between(base: str, head: str, *also_known: str) -> list[str]:
    """Commits reachable from head but not from base (or `also_known`), newest first.

    Compares full ancestry sets instead of asking `git rev-list base..head`.
    Merge-queue commits carry committer dates out of order, and git's
    date-based range walk then lists commits that base already contains (a
    queue group once reported main's own merge commit as a PR commit).
    """
    known = set(git("rev-list", base, *also_known).splitlines())
    return [sha for sha in git("rev-list", head).splitlines() if sha not in known]


def check_commits(base: str, head: str, branch: str, also_known: tuple[str, ...] = (),
                  *, email_exempt: Callable[[str], bool] | None = None) -> int:
    for sha in (base, head, *also_known):
        if re.fullmatch(r"[0-9a-f]{40}", sha) is None:
            raise ValueError("identity policy requires full base/head SHAs")
        git("cat-file", "-e", f"{sha}^{{commit}}")
    count = 0
    for sha in commits_between(base, head, *also_known):
        name, author, committer, message = git(
            "show", "-s", "--format=%an%x00%ae%x00%ce%x00%B", sha
        ).split("\0", 3)
        for role, email in (("author", author), ("committer", committer)):
            if (re.fullmatch(r"[^@\s]+@users\.noreply\.github\.com", email)
                    or email == "noreply@github.com"):
                continue
            if email_exempt is not None and email_exempt(sha):
                break
            # Do not repeat a private email in public CI logs.
            raise ValueError(f"{sha}: {role} email must be GitHub noreply")
        agent = (branch.startswith(AGENT_ATTRIBUTION_POLICY["branch_prefix"])
                 or name == AGENT_ATTRIBUTION_POLICY["bot_name"]
                 or author == AGENT_ATTRIBUTION_POLICY["bot_email"])
        trailers = git("interpret-trailers", "--parse", input=message).splitlines()
        attributed = any(
            line.partition(":")[0].lower() == "co-authored-by"
            and line.partition(":")[2].strip() == AGENT_ATTRIBUTION_POLICY["coauthor"]
            for line in trailers
        )
        if agent and not attributed:
            raise ValueError(f"{sha}: {branch} agent commit missing alfonso-aft co-author trailer")
        count += 1
    return count


def pr_commit_authors(repository: str, number: int) -> dict[str, str | None]:
    # Capture both streams: the API response includes raw commit emails.
    result = subprocess.run(
        ["gh", "api", "--paginate", "--slurp", f"repos/{repository}/pulls/{number}/commits?per_page=100"],
        capture_output=True, check=True, timeout=60,
    )
    return {commit["sha"]: (commit["author"] or {}).get("login")
            for page in json.loads(result.stdout) for commit in page}


def own_fork_commit(pr: dict, sha: str,
                    lookup_authors: Callable[[str, int], dict[str, str | None]]) -> bool:
    failure = f"{sha}: GitHub PR commit author lookup failed"
    try:
        base_repo = pr["base"]["repo"]["full_name"]
        head_repo = pr["head"]["repo"]["full_name"]
        if not base_repo or not head_repo:
            raise ValueError
        if head_repo.casefold() == base_repo.casefold():
            return False
        pr_login = (pr["user"] or {}).get("login")
        commit_login = lookup_authors(base_repo, pr["number"]).get(sha)
    except (AttributeError, KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError):
        raise ValueError(failure) from None
    if not (isinstance(pr_login, str) and pr_login and isinstance(commit_login, str) and commit_login):
        raise ValueError(f"{failure}: missing GitHub author login")
    # The noreply rule protects our own identities. Let outside authors
    # use their public email, but only on commits GitHub attributes to
    # them on their own fork PR.
    return commit_login == pr_login


def check_pr_commits(base: str, pr: dict, also_known: tuple[str, ...] = ()) -> int:
    lookup_authors = cache(pr_commit_authors)

    return check_commits(base, pr["head"]["sha"], pr["head"]["ref"], also_known,
                         email_exempt=lambda sha: own_fork_commit(pr, sha, lookup_authors))


def train_member_heads(base: str, head: str) -> dict[str, str]:
    merges = []
    for record in git("rev-list", "--first-parent", "--parents", head).splitlines():
        sha, *parents = record.split()
        if sha == base:
            break
        if len(parents) == 2:
            merges.append(parents)
    else:
        # Without a first-parent path back to main, the merge sequence cannot
        # identify which PRs were added to the train.
        return {}

    # A merge may waive emails only for commits it introduces. Commits from
    # a previous train member or made directly on the train are already in
    # the first parent's history, even if a later PR also contains them.
    members = {}
    for previous, member_head in merges:
        members.update(dict.fromkeys(commits_between(previous, member_head), member_head))
    return members


def check_train_commits(base: str, head: str, branch: str, repository: str) -> int:
    member_heads = cache(train_member_heads)
    lookup_authors = cache(pr_commit_authors)

    @cache
    def matching_prs(member_head: str) -> list[dict]:
        queue = import_module("merge-queue-search")
        return [pr for pr in queue.lookup_member_prs(repository, member_head)
                if queue.is_member_pr(pr, repository, member_head)]

    def email_exempt(sha: str) -> bool:
        member_head = member_heads(base, head).get(sha)
        if member_head is None:
            return False
        try:
            prs = matching_prs(member_head)
        except (AttributeError, KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError):
            # GitHub errors may include response data; only log local SHAs.
            raise ValueError(f"{sha}: GitHub train PR lookup failed for merged head {member_head}") from None
        if len(prs) > 1:
            raise ValueError(f"{sha}: ambiguous GitHub train PRs for merged head {member_head}")
        return bool(prs) and own_fork_commit(prs[0], sha, lookup_authors)

    return check_commits(base, head, branch, email_exempt=email_exempt)


def fetched_main() -> tuple[str, ...]:
    """The fetched `origin/main` commit, or nothing when it isn't fetched."""
    try:
        return (git("rev-parse", "--verify", "--quiet", "origin/main^{commit}"),)
    except subprocess.CalledProcessError:
        return ()


def check_queue_commits(base: str, head: str, ref: str | None, repository: str) -> int:
    # Use the PR bound to each original head, not the queue merge's author.
    queue = import_module("merge-queue-search")
    return sum(check_pr_commits(base, pr) for pr in queue.queue_pull_requests(base, head, ref, repository))


def check_event(event: str, payload: dict) -> int:
    if event == "pull_request":
        pr = payload["pull_request"]
        head = pr["head"]["sha"]
        if git("rev-parse", "HEAD") != head:
            raise ValueError("PR identity checkout does not match the original head")
        # The event's base SHA can predate the main a PR branch later merged
        # in, which would count main's own landed commits as the PR's. Commits
        # already on main passed this policy when they landed, so exclude
        # them. Without a fetched main, keep the stricter event base alone.
        return check_pr_commits(pr["base"]["sha"], pr, fetched_main())
    if event == "merge_group":
        group = payload["merge_group"]
        return check_queue_commits(group["base_sha"], group["head_sha"],
                                   group["head_ref"], payload["repository"]["full_name"])
    if event == "push":
        head = payload["after"]
        if git("rev-parse", "HEAD") != head:
            raise ValueError("identity checkout does not match the push SHA")
        if payload["ref"] != "refs/heads/main":
            # A branch's first push has an all-zero before SHA, so classify
            # its main-based range.
            base = git("merge-base", "origin/main", head)
            branch = payload["ref"].removeprefix("refs/heads/")
            if payload["ref"].startswith("refs/heads/train/"):
                return check_train_commits(base, head, branch, payload["repository"]["full_name"])
            return check_commits(base, head, branch)
        base = payload["before"]
        queue = import_module("merge-queue-search")
        commits = queue.first_parent_between(base, head)
        if commits and all(len(git("show", "-s", "--format=%P", sha).split()) == 2 for sha in commits):
            return check_queue_commits(base, head, None, payload["repository"]["full_name"])
        # Pre-cutover direct pushes still get the universal email check. Once
        # queue protection is enabled, main arrives through the PR path above.
        return check_commits(base, head, "main")
    raise ValueError(f"unsupported landing identity event: {event}")
