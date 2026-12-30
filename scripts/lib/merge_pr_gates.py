"""Read merge policy from GitHub and check the pinned PR against it."""

import json
import os
import re
import subprocess
import sys
import time
from urllib.parse import quote

from landing_policy import is_delivery_bot


DEFAULTS = {
    "base": "main",
    "review_bots": ["greptile-apps"],
    "review_wait_seconds": 1200,
    "review_absent_grace_seconds": 180,
    "settle_minutes": 5,
    "findings_check": "",
    "required_workflows": ["Tests"],
    "refuse_closing_keywords": True,
    "ci_gate": "head",
    "check_branch_prefix": "train/check-pr-",
    "merge_method": "merge",
}
LOGIN = re.compile(r"[A-Za-z0-9][A-Za-z0-9-]*(?:\[bot\])?")
OID = re.compile(r"[a-f0-9]{40}")
HTTP_404 = re.compile(r"\bHTTP\s+404\b|\b404\s+Not Found\b")
CLOSING_KEYWORD = re.compile(
    r"\b(?:fix(?:es|ed)?|clos(?:e|es|ed)|resolv(?:e|es|ed))(?:\s*:\s*|\s+)"
    r"(?:https?://github\.com/[\w.-]+/[\w.-]+/issues/|(?:[\w.-]+/[\w.-]+)?#)\d+\b",
    re.IGNORECASE,
)


# Waiting for CI takes up to hours of polling, so one broken connection must
# not end it. An answer from GitHub, also an error, is never asked for again.
BROKEN_CONNECTION = re.compile(
    r"connection reset by peer|connection refused|broken pipe|unexpected EOF|i/o timeout"
    r"|TLS handshake timeout|no such host|network is unreachable"
    r"|Could not resolve host|Connection timed out|Failed to connect to|Recv failure",
    re.IGNORECASE)
READ_RETRY_SECONDS = (2, 5, 15, 30)


def read_with_retries(run, sleep=time.sleep):
    """Repeat `run`, which only reads, while its connection breaks."""
    for delay in (*READ_RETRY_SECONDS, None):
        result = run()
        output = result.stderr if isinstance(result.stderr, str) else result.stderr.decode(errors="replace")
        if not result.returncode or delay is None or not BROKEN_CONNECTION.search(output):
            return result
        print(f"merge-pr: the connection to GitHub broke; trying again in {delay} seconds",
              file=sys.stderr, flush=True)
        sleep(delay)


def gh(*args):
    def run():
        return subprocess.run([os.environ["OPERATOR_GH"], *args], text=True, capture_output=True)

    reads = args[0] == "api" and ("--method" not in args or args[args.index("--method") + 1] == "GET")
    result = read_with_retries(run) if reads else run()
    if result.returncode:
        raise ValueError(f"GitHub request failed: {result.stderr.strip()}")
    return result.stdout.strip()


def api(endpoint, *args):
    return json.loads(gh("api", endpoint, *args))


def pages(endpoint):
    data = api(endpoint, "--paginate", "--slurp")
    if not isinstance(data, list) or not data or any(not isinstance(page, list) for page in data):
        raise ValueError("malformed paginated GitHub response")
    return [item for page in data for item in page]


def single_line(value):
    return isinstance(value, str) and value == value.strip() and not any(ord(c) < 32 for c in value)


def validate_config(data):
    if not isinstance(data, dict):
        raise ValueError("expected a JSON object in .github/merge-pr.json")
    if data.keys() - DEFAULTS.keys():
        raise ValueError(f"unknown .github/merge-pr.json field(s): {', '.join(sorted(data.keys() - DEFAULTS.keys()))}")
    config = {**DEFAULTS, **data}
    for key in ("review_wait_seconds", "review_absent_grace_seconds", "settle_minutes"):
        if type(config[key]) is not int or not 0 <= config[key] <= 2147483647:
            raise ValueError(f"{key} must be a nonnegative integer (at most 2147483647)")
    for key in ("base", "check_branch_prefix"):
        name = config[key]
        ref = f"refs/heads/{name}" + ("1" if key == "check_branch_prefix" else "")
        if (not single_line(name) or not name or name.startswith("-")
                or subprocess.run(["git", "check-ref-format", ref]).returncode):
            raise ValueError(f"{key} must name a valid branch or branch prefix")
    for key in ("review_bots", "required_workflows"):
        values = config[key]
        if (not isinstance(values, list) or key == "required_workflows" and not values
                or any(not single_line(v) or not v for v in values) or len(set(values)) != len(values)):
            raise ValueError(f"{key} must list distinct nonempty names")
    if any(not LOGIN.fullmatch(bot) for bot in config["review_bots"]):
        raise ValueError("review_bots must contain GitHub logins")
    if not single_line(config["findings_check"]):
        raise ValueError("findings_check must be a check name or the empty string")
    if type(config["refuse_closing_keywords"]) is not bool:
        raise ValueError("refuse_closing_keywords must be a boolean")
    if config["ci_gate"] not in ("head", "merged-tree"):
        raise ValueError("ci_gate must be 'head' or 'merged-tree'")
    if config["merge_method"] not in ("merge", "squash"):
        raise ValueError("merge_method must be 'merge' or 'squash'")
    if config["ci_gate"] == "merged-tree" and config["merge_method"] == "squash":
        raise ValueError("merged-tree CI cannot be combined with merge_method 'squash'")
    return config


def print_config(repo):
    # The repository sets its default branch. The PR author can select a target,
    # so using the PR's target to look up policy would let them pick the rules.
    default_branch = api(f"repos/{repo}")["default_branch"]
    if not isinstance(default_branch, str) or not default_branch:
        raise ValueError(f"could not identify the default branch of {repo}")
    try:
        raw = gh("api", f"repos/{repo}/contents/.github/merge-pr.json", "--method", "GET",
                 "-f", f"ref=refs/heads/{default_branch}", "-H", "Accept: application/vnd.github.raw+json")
    except ValueError as error:
        if not HTTP_404.search(str(error)):
            raise
        raw = "{}"
    config = validate_config(json.loads(raw))
    for key, value in config.items():
        if key == "review_bots":
            value = " ".join(value)
        elif isinstance(value, (list, bool)):
            value = json.dumps(value, ensure_ascii=True)
        print(value)


def pull(repo, pr, head):
    result = api(f"repos/{repo}/pulls/{pr}")
    if result["head"]["sha"] != head:
        raise ValueError(f"PR head changed since {head} was pinned for admission; not overridable")
    return result


def count_post_head_findings(repo, pr, head_ts):
    endpoint = f"repos/{repo}/pulls/{pr}"
    author = api(endpoint)["user"]["login"]
    if not isinstance(author, str) or not LOGIN.fullmatch(author):
        raise ValueError(f"could not identify the author of PR #{pr}")
    author = author.casefold()

    def is_author(user):
        login = user.get("login") if isinstance(user, dict) else None
        return isinstance(login, str) and login.casefold() == author

    comments = pages(f"{endpoint}/comments")
    reviews = pages(f"{endpoint}/reviews")
    own_bot = repo.casefold() == "cortexkit/aft"
    reply_only = {}
    count = 0
    # Check every comment in a review, even if it is older than the head.
    for comment in comments:
        reply = own_bot and is_delivery_bot(comment.get("user")) and comment.get("in_reply_to_id") is not None
        review_id = comment.get("pull_request_review_id")
        if review_id is not None:
            reply_only[review_id] = reply_only.get(review_id, True) and reply
        if not reply and not is_author(comment.get("user")) and comment["created_at"] > head_ts:
            count += 1
    for review in reviews:
        if (is_author(review.get("user")) or review["state"] in ("APPROVED", "PENDING")
                or review["submitted_at"] <= head_ts):
            continue
        if (reply_only.get(review.get("id"), False) and review.get("body") == ""
                and is_delivery_bot(review.get("user"))):
            continue
        count += 1
    return count


def check_github_changes(repo, pr, head, ack):
    info = pull(repo, pr, head)
    count = info["changed_files"]
    if type(count) is not int or not 0 <= count <= 3000:
        raise ValueError(f"could not verify all changed files for PR #{pr}")
    files = pages(f"repos/{repo}/pulls/{pr}/files?per_page=100")
    if len(files) != count or len({file["filename"] for file in files}) != count:
        raise ValueError(f"incomplete changed-file listing for PR #{pr}")
    # A move out of .github is as significant as a move into it: both can
    # remove or alter the controls that are supposed to govern the merge.
    if not any(path.startswith(".github/") for file in files
               for path in (file["filename"], file.get("previous_filename", ""))):
        return
    source = info["head"]["repo"]
    login = info["user"]["login"]
    if source and source["full_name"].casefold() == repo.casefold():
        if not LOGIN.fullmatch(login):
            raise ValueError(f"could not identify the author of PR #{pr}")
        try:
            permission = api(f"repos/{repo}/collaborators/{quote(login, safe='')}/permission")["permission"]
        except ValueError as error:
            if not HTTP_404.search(str(error)):
                raise
            permission = "none"
        if permission in ("write", "maintain", "admin"):
            return
    if not re.fullmatch(r"\s*[^:\s][^:\n]*:\s*\S[^\n]*", ack):
        raise ValueError(f'outside PR #{pr} changes .github/; use --ack-github-changes "<name>: reason" after review')
    print(f"merge-pr: ACK - .github/ changes on outside PR #{pr} reviewed by {ack}")


def check_message(value, where):
    if not isinstance(value, str):
        raise ValueError(f"could not verify {where} for closing keywords")
    match = CLOSING_KEYWORD.search(value)
    if match:
        raise ValueError(f"closing keyword in {where}: {match.group()!r}")


# GitHub lists at most this many commits of a pull request.
PR_COMMITS_LIMIT = 250


def pr_commits(repo, pr, head, info):
    if info["commits"] <= PR_COMMITS_LIMIT:
        return pages(f"repos/{repo}/pulls/{pr}/commits?per_page=100")
    # The comparison with the base lists all of them, page by page.
    data = api(f"repos/{repo}/compare/{info['base']['sha']}...{head}?per_page=100", "--paginate", "--slurp")
    if not isinstance(data, list) or not data or any(
            not isinstance(page, dict) or not isinstance(page.get("commits"), list) for page in data):
        raise ValueError("malformed paginated GitHub response")
    return [commit for page in data for commit in page["commits"]]


def check_pr_messages(repo, pr, head, ci_gate, merge_method):
    info = pull(repo, pr, head)
    title = info["title"]
    body = info["body"] if info["body"] is not None else ""
    check_message(title, f"PR #{pr} title")
    check_message(body, f"PR #{pr} description")
    if ci_gate == "head":
        # GitHub can derive the merge/squash message from the title, description
        # or commits. Check the combined form as well as each source on its own.
        check_message(f"{title}\n\n{body}", f"PR #{pr} merge message")
        label = info["head"].get("label")
        if label and merge_method == "merge":
            # A regular merge can prefix its message with the source branch.
            # Check that prefix together with the text GitHub can place after it.
            source = label.replace(":", "/", 1)
            subject = f"Merge pull request #{pr} from {source}"
            for text in (title, body):
                check_message(f"{subject}\n\n{text}", f"PR #{pr} merge message")
    commits = pr_commits(repo, pr, head, info)
    if (len(commits) != info["commits"] or not commits or commits[-1]["sha"] != head
            or len({commit["sha"] for commit in commits}) != len(commits)):
        raise ValueError(f"could not verify all commit messages for PR #{pr}")
    for commit in commits:
        check_message(commit["commit"]["message"], f"commit {commit['sha']} on PR #{pr}")


def _head_identity_matches(pr_data, head, run, *, allow_base_repo=False):
    pr_head = pr_data["head"]
    head_repo = (pr_head.get("repo") or {}).get("full_name")
    head_ref = pr_head.get("ref")
    if not (head_repo and head_ref and run.get("head_sha") == head and run.get("head_branch") == head_ref):
        return False
    run_repo = (run.get("head_repository") or {}).get("full_name")
    if run_repo == head_repo:
        return True
    if not allow_base_repo or not run_repo:
        return False
    pr_base = pr_data.get("base") or {}
    return run_repo == (pr_base.get("repo") or {}).get("full_name")


def _unique_open_pr_at_head(repo, pr_number, head):
    # List all open PRs: GitHub's commit-to-PR endpoint can omit fork PRs,
    # including a second PR that shares the same head.
    matching = set()
    try:
        for candidate in pages(f"repos/{repo}/pulls?state=open&per_page=100"):
            number = candidate["number"]
            sha = candidate["head"]["sha"]
            if candidate["state"] != "open" or type(number) is not int or number <= 0 or not OID.fullmatch(sha):
                return False
            if sha == head:
                matching.add(number)
    except (ValueError, KeyError, TypeError, OSError):
        return False
    return matching == {pr_number}


def _search_commit_prs(repo, head):
    # A closed PR can also have started the run. Search for the commit in
    # PRs of any state, not just PRs whose current head is the commit.
    query = quote(f"{head} repo:{repo} is:pr", safe="")
    try:
        results = api(f"search/issues?q={query}&per_page=100", "--paginate", "--slurp")
        if not isinstance(results, list) or not results:
            raise ValueError("malformed search response")
        count = results[0]["total_count"]
        matching = set()
        for page in results:
            if (page["incomplete_results"] is not False or type(page["total_count"]) is not int
                    or page["total_count"] != count or not isinstance(page["items"], list)):
                raise ValueError("incomplete or malformed search results")
            for item in page["items"]:
                number = item["number"]
                if (type(number) is not int or number <= 0 or number in matching
                        or not isinstance(item["pull_request"], dict)):
                    raise ValueError("invalid or duplicate pull request in search results")
                matching.add(number)
        if len(matching) != count:
            raise ValueError("search result count did not match the returned pull requests")
        if not matching:
            raise ValueError("search returned no pull requests")
    except (ValueError, KeyError, TypeError, OSError) as error:
        raise ValueError(f"GitHub pull request search for commit {head} failed: {error}; retry in a few minutes") from error
    return matching


def _review_rerun_target(repo, pr, head, pr_number, ordered, skip_index):
    # Find the newest older pull_request_target run tied to this PR, so a
    # refusal can name a concrete run to rerun. Returns its id or None.
    for older in ordered[skip_index + 1:]:
        suite = (older.get("check_suite") or {}).get("id")
        if type(suite) is not int or suite <= 0:
            continue
        try:
            runs = [run for page in api(f"repos/{repo}/actions/runs?check_suite_id={suite}&per_page=100",
                                        "--paginate", "--slurp") for run in page["workflow_runs"]
                    if run.get("check_suite_id") == suite]
        except (ValueError, KeyError, TypeError, OSError):
            continue
        if len(runs) != 1:
            continue
        candidate = runs[0]
        candidate_id = candidate.get("id")
        if type(candidate_id) is not int or candidate_id <= 0:
            continue
        if candidate.get("event") != "pull_request_target":
            continue
        links = candidate.get("pull_requests")
        if not isinstance(links, list) or not all(isinstance(link, dict) for link in links):
            continue
        if not links:
            try:
                if not _head_identity_matches(pull(repo, pr, head), head, candidate):
                    continue
            except ValueError:
                continue
            return candidate_id
        if any(link.get("number") == pr_number
               and (link.get("head") or {}).get("sha") == head for link in links):
            return candidate_id
    return None


def _review_unproven(repo, pr, head, name, run_id, ordered, skip_index):
    # Name the cause (the review run cannot be tied to the PR) and a remedy
    # (rerun the tied pull_request_target run) with real ids.
    pr_number = int(pr)
    target = _review_rerun_target(repo, pr, head, pr_number, ordered, skip_index)
    if target is not None:
        return (f"the newest '{name}' run on this head is a pull_request_review run "
                f"(id {run_id}) that can't be tied to PR #{pr}; "
                f"rerun the pull_request_target run (id {target})")
    return (f"the newest '{name}' run on this head is a pull_request_review run "
            f"(id {run_id}) that can't be tied to PR #{pr}; "
            "no tied pull_request_target run on this head, inspect and rerun it by hand")


def findings_check(repo, pr, head, name, already_reran, timeout, poll):
    endpoint = f"repos/{repo}/commits/{head}/check-runs?per_page=100"
    matches = [check for page in api(endpoint, "--paginate", "--slurp") for check in page["check_runs"]
               if check["name"] == name and check["head_sha"] == head
               and check["app"]["slug"] == "github-actions"]
    if not matches:
        return 0
    # Several runs of the check can exist for the same head: each pull_request
    # event (such as opened and ready_for_review) runs the check again on the
    # same head, and a head shared by several PRs can carry a run from each of
    # them. Decide by the newest run (highest check-run id) that belongs to
    # this PR.
    for candidate in matches:
        if type(candidate.get("id")) is not int:
            raise ValueError(f"could not identify the newest '{name}' check on PR #{pr} at {head}")
    ordered = sorted(matches, key=lambda candidate: candidate["id"], reverse=True)
    # Match the check suite, not a workflow with a similar name. A single head
    # can be shared by multiple PRs, and a pull_request_target run can have a
    # base SHA even though its check is reported on the PR head. Only a run
    # that provably belongs to another PR is skipped; a newer run that cannot
    # be resolved refuses instead of falling back to an older run.
    pr_number = int(pr)
    skipped_run_id = None
    for index, check in enumerate(ordered):
        suite = (check.get("check_suite") or {}).get("id")
        if type(suite) is not int or suite <= 0:
            raise ValueError(f"could not identify the check suite for '{name}' on PR #{pr}")
        runs = [run for page in api(f"repos/{repo}/actions/runs?check_suite_id={suite}&per_page=100",
                                    "--paginate", "--slurp") for run in page["workflow_runs"]
                if run.get("check_suite_id") == suite]
        if len(runs) != 1:
            ids = ", ".join(str(run.get("id")) for run in runs) or "none"
            raise ValueError(f"could not identify one '{name}' run in check suite {suite} (run IDs: {ids})")
        run = runs[0]
        run_id = run.get("id")
        event = run.get("event")
        unproven = f"cannot prove '{name}' run {run_id} belongs to PR #{pr} at {head}; inspect and rerun it by hand"
        if type(run_id) is not int or run_id <= 0:
            raise ValueError(unproven)
        links = run.get("pull_requests")
        if event == "pull_request_review":
            if not isinstance(links, list) or not all(isinstance(link, dict) for link in links):
                raise ValueError(_review_unproven(repo, pr, head, name, run_id, ordered, index))
            if links:
                linked_numbers = [link.get("number") for link in links]
                if all(type(number) is int and number > 0 and number != pr_number
                       for number in linked_numbers):
                    if skipped_run_id is None:
                        skipped_run_id = run_id
                    continue
            pr_data = pull(repo, pr, head)
            if not _head_identity_matches(pr_data, head, run):
                # GitHub can report the base repository for a fork review run.
                # Without a fork identity, any other PR containing the commit
                # prevents us from attributing the run to this PR.
                if (links or not _head_identity_matches(pr_data, head, run, allow_base_repo=True)
                        or _search_commit_prs(repo, head) != {pr_number}):
                    raise ValueError(_review_unproven(repo, pr, head, name, run_id, ordered, index))
            # An open PR sharing the head might not be in the search index yet.
            if not links and not _unique_open_pr_at_head(repo, pr_number, head):
                raise ValueError(_review_unproven(repo, pr, head, name, run_id, ordered, index))
            if links and not any(link.get("number") == pr_number
                                 and (link.get("head") or {}).get("sha") == head
                                 for link in links):
                raise ValueError(_review_unproven(repo, pr, head, name, run_id, ordered, index))
            break
        if event not in ("pull_request", "pull_request_target"):
            raise ValueError(unproven)
        if not isinstance(links, list) or not all(isinstance(link, dict) for link in links):
            raise ValueError(unproven)
        if not links:
            # GitHub can omit PR links for fork runs. Require the full head
            # identity: a SHA alone can be shared across forks and branches.
            if not _head_identity_matches(pull(repo, pr, head), head, run):
                raise ValueError(unproven)
        elif not any(link.get("number") == pr_number
                     and (link.get("head") or {}).get("sha") == head
                     for link in links):
            linked_numbers = [link.get("number") for link in links]
            if not all(type(number) is int and number > 0 and number != pr_number for number in linked_numbers):
                raise ValueError(unproven)
            if skipped_run_id is None:
                skipped_run_id = run_id
            continue
        break
    else:
        raise ValueError(f"cannot prove '{name}' run {skipped_run_id} belongs to PR #{pr} at {head}; inspect and rerun it by hand")
    if check["status"] != "completed":
        return 8  # Pending, not a result the admission gates can rely on.
    if check["conclusion"] in ("success", "neutral", "skipped"):
        return 0
    if already_reran == "1":
        raise ValueError(f"'{name}' check on PR #{pr} is still red after the rerun")
    if links:  # Without PR links, the head lookup above already checked the pinned SHA.
        pull(repo, pr, head)
    run_url = f"repos/{repo}/actions/runs/{run_id}"
    attempt = run["run_attempt"]
    if type(attempt) is not int or attempt < 1:
        raise ValueError(f"could not identify the attempt of '{name}' run {run_id}")
    # Resolving a thread does not schedule another Actions run. Request one
    # attempt and wait for that attempt, not the old completed red result.
    gh("api", f"{run_url}/rerun", "--method", "POST")
    print(f"merge-pr: reran '{name}' run {run_id} for PR #{pr}; waiting", file=sys.stderr, flush=True)
    deadline = time.monotonic() + float(timeout)
    while True:
        pull(repo, pr, head)
        current = api(run_url)
        if current["id"] != run_id or current["check_suite_id"] != suite:
            raise ValueError(f"could not verify rerun of '{name}' run {run_id}")
        if current["run_attempt"] > attempt and current["status"] == "completed":
            if current["conclusion"] != "success":
                raise ValueError(f"'{name}' run {run_id} rerun concluded {current['conclusion']!r}")
            return 10  # Ask the shell to start admission over, including the thread read.
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise ValueError(f"timed out waiting for '{name}' run {run_id} on PR #{pr}")
        time.sleep(min(float(poll), remaining))


def main(args):
    command, *params = args
    try:
        if command == "config":
            print_config(*params)
        elif command == "github-changes":
            check_github_changes(*params)
        elif command == "closing-keywords":
            check_pr_messages(*params)
        elif command == "post-head-findings":
            print(count_post_head_findings(*params))
        elif command == "findings":
            return findings_check(*params)
        else:
            raise ValueError(f"unknown merge gate: {command}")
    except (ValueError, KeyError, TypeError, OSError) as error:
        print(f"merge-pr: REFUSED - {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
