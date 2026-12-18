use super::{
    check_deadline, inventory, rename_guard, Commit, Parent, Revision, Run, BAD_REVISION, HOST,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{collections::BTreeSet, path::PathBuf, time::Instant};

const PAGE_SIZE: usize = 100;

pub(super) struct Preflight {
    gh: PathBuf,
    deadline: Instant,
}

impl Preflight {
    pub(super) fn new(deadline: Instant) -> Result<Self, String> {
        check_deadline(deadline)?;
        let gh = rename_guard::resolve_preflight_gh()
            .ok_or("could not use the guarded operator GitHub read path")?;
        Ok(Self { gh, deadline })
    }

    pub(super) fn check_time(&self) -> Result<(), String> {
        check_deadline(self.deadline)
    }

    pub(super) fn command(&self, args: &[&str], description: &str) -> Result<String, String> {
        self.check_time()?;
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let result = rename_guard::read_preflight_gh(
            &self.gh,
            &args,
            self.deadline,
            rename_guard::MAX_WORKFLOW_BYTES,
        );
        self.check_time()?;
        result.map_err(|_| format!("could not read {description}"))
    }

    pub(super) fn get(&self, path: &str, headers: &[&str]) -> Result<String, String> {
        let mut args = vec!["api", path, "--hostname", HOST];
        args.extend_from_slice(headers);
        self.command(&args, path)
    }

    pub(super) fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        serde_json::from_str(&self.get(path, &[])?)
            .map_err(|_| format!("invalid GitHub reply for {path}"))
    }

    pub(super) fn pages<T: DeserializeOwned>(
        &self,
        path: &str,
        key: &str,
        search_limit: Option<usize>,
        id: impl Fn(&T) -> u64,
    ) -> Result<Vec<T>, String> {
        let mut rows = Vec::new();
        let mut ids = BTreeSet::new();
        let mut expected = None;
        let separator = if path.contains('?') { '&' } else { '?' };
        let incomplete = || format!("incomplete or inconsistent {key} listing for {path}");
        for page in 1.. {
            let mut reply: serde_json::Map<String, Value> = self.json(&format!(
                "{path}{separator}per_page={PAGE_SIZE}&page={page}"
            ))?;
            let count = reply
                .remove("total_count")
                .and_then(|v| v.as_u64())
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(incomplete)?;
            if search_limit.is_some_and(|limit| count >= limit)
                || expected.is_some_and(|total| total != count)
            {
                return Err(incomplete());
            }
            expected = Some(count);
            let items: Vec<T> = serde_json::from_value(reply.remove(key).ok_or_else(incomplete)?)
                .map_err(|_| incomplete())?;
            if items.len() != count.saturating_sub(rows.len()).min(PAGE_SIZE)
                || items.iter().map(&id).any(|id| id == 0 || !ids.insert(id))
            {
                return Err(incomplete());
            }
            rows.extend(items);
            if rows.len() == count {
                return Ok(rows);
            }
        }
        unreachable!("page traversal is bounded by the reported count and the read deadline")
    }
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    head: PullSide,
    base: PullSide,
}

#[derive(Deserialize)]
struct PullSide {
    sha: String,
    repo: PullRepo,
}

#[derive(Deserialize)]
struct PullRepo {
    full_name: String,
    owner: PullOwner,
}

#[derive(Deserialize)]
struct PullOwner {
    #[serde(rename = "type")]
    kind: inventory::Owner,
}

#[derive(Deserialize)]
struct Comparison {
    status: String,
    base_commit: Parent,
    merge_base_commit: Parent,
}

pub(super) fn bind_pull(
    reader: &Preflight,
    executed: &Revision<'_>,
    run: &Run,
    number: u64,
) -> Result<inventory::Owner, String> {
    let repo = executed.repository;
    let commit: Commit = reader.json(&format!("repos/{repo}/commits/{}", executed.sha))?;
    if !commit.sha.eq_ignore_ascii_case(executed.sha) {
        return Err(format!(
            "{BAD_REVISION}: GitHub returned a different merge SHA"
        ));
    }
    let [base, head] = commit.parents.as_slice() else {
        return Err(format!(
            "{BAD_REVISION}: the merge commit must have exactly two parents"
        ));
    };
    if !head.sha.eq_ignore_ascii_case(&run.head_sha) {
        return Err(format!(
            "{BAD_REVISION}: its second parent does not match the run's head SHA"
        ));
    }
    if run
        .pull_requests
        .as_ref()
        .is_some_and(|pulls| !pulls.is_empty() && !pulls.iter().any(|pull| pull.number == number))
    {
        return Err(format!(
            "{BAD_REVISION}: run metadata does not list PR #{number}"
        ));
    }
    let pull: Pull = reader.json(&format!("repos/{repo}/pulls/{number}"))?;
    if pull.number != number
        || !pull.head.sha.eq_ignore_ascii_case(&run.head_sha)
        || !pull
            .head
            .repo
            .full_name
            .eq_ignore_ascii_case(&run.head_repository.full_name)
        || !pull.base.repo.full_name.eq_ignore_ascii_case(repo)
    {
        return Err(format!(
            "{BAD_REVISION}: PR #{number} does not match the run's head and base"
        ));
    }
    Revision::new(repo, &base.sha).ok_or(BAD_REVISION)?;
    Revision::new(repo, &pull.base.sha).ok_or(BAD_REVISION)?;
    if !base.sha.eq_ignore_ascii_case(&pull.base.sha) {
        // Compare to the immutable base tip reported by the PR, not to a
        // branch name that may have moved since the PR read.
        let history: Comparison = reader.json(&format!(
            "repos/{repo}/compare/{}...{}?per_page=1",
            base.sha, pull.base.sha
        ))?;
        if history.status != "ahead"
            || !history.base_commit.sha.eq_ignore_ascii_case(&base.sha)
            || !history
                .merge_base_commit
                .sha
                .eq_ignore_ascii_case(&base.sha)
        {
            return Err(format!(
                "{BAD_REVISION}: the first parent is not on PR #{number}'s base branch history"
            ));
        }
    }
    Ok(pull.base.repo.owner.kind)
}

#[cfg(test)]
#[test]
fn expired_approval_preflight_refuses_before_reading() {
    let target = super::Target {
        repository: "owner/repo".into(),
        run_id: 42,
    };
    let (result, reads) = rename_guard::with_test_preflight_runner(
        |_| panic!("expired preflight started a read"),
        || target.check(Instant::now()),
    );
    assert_eq!(reads, 0);
    assert_eq!(result.unwrap_err(), "the workflow safety check timed out");
}
