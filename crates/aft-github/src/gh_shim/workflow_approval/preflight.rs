use super::{
    check_deadline, history, inventory, rename_guard, Commit, Revision, Run, BAD_REVISION, HOST,
    TIMED_OUT,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

const PAGE_SIZE: usize = 100;
// One stuck request must not use up the whole check's time. A gh process on a
// busy computer can take several seconds before it sends anything.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
// Low enough not to slow down a busy computer or trip GitHub's limit on
// simultaneous requests.
const PARALLEL_REQUESTS: usize = 6;

pub(super) struct Preflight {
    gh: PathBuf,
    deadline: Instant,
    request_limit: Duration,
}

impl Preflight {
    pub(super) fn new(deadline: Instant) -> Result<Self, String> {
        check_deadline(deadline)?;
        let gh = rename_guard::resolve_preflight_gh()
            .ok_or("could not use the guarded operator GitHub read path")?;
        Ok(Self {
            gh,
            deadline,
            request_limit: REQUEST_LIMIT,
        })
    }

    pub(super) fn check_time(&self) -> Result<(), String> {
        check_deadline(self.deadline)
    }

    pub(super) fn command(&self, args: &[&str], description: &str) -> Result<String, String> {
        self.read(args, description, rename_guard::MAX_WORKFLOW_BYTES)
    }

    fn read(&self, args: &[&str], description: &str, cap: u64) -> Result<String, String> {
        self.check_time()?;
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let deadline = self.deadline.min(Instant::now() + self.request_limit);
        let result = rename_guard::read_preflight_gh(&self.gh, &args, deadline, cap);
        check_deadline(deadline)?;
        result.map_err(|_| format!("could not read {description}"))
    }

    pub(super) fn get(&self, path: &str, headers: &[&str]) -> Result<String, String> {
        let mut args = vec!["api", path, "--hostname", HOST];
        args.extend_from_slice(headers);
        self.command(&args, path)
    }

    /// Reads all paths, several at a time. One failure stops the rest and is
    /// returned with its position.
    pub(super) fn get_many(
        &self,
        paths: &[String],
        cap: u64,
    ) -> Result<Vec<String>, (usize, String)> {
        self.check_time().map_err(|reason| (0, reason))?;
        let requests: Vec<Vec<String>> = paths
            .iter()
            .map(|path| {
                ["api", path, "--hostname", HOST]
                    .map(str::to_owned)
                    .to_vec()
            })
            .collect();
        rename_guard::read_preflight_gh_batch(
            &self.gh,
            &requests,
            PARALLEL_REQUESTS,
            self.request_limit,
            self.deadline,
            cap,
        )
        .map_err(|failure| {
            let reason = if failure.timed_out {
                TIMED_OUT.into()
            } else {
                format!("could not read {}", paths[failure.index])
            };
            (failure.index, reason)
        })
    }

    pub(super) fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        self.json_capped(path, rename_guard::MAX_WORKFLOW_BYTES)
    }

    pub(super) fn json_capped<T: DeserializeOwned>(
        &self,
        path: &str,
        cap: u64,
    ) -> Result<T, String> {
        serde_json::from_str(&self.read(&["api", path, "--hostname", HOST], path, cap)?)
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
    #[serde(rename = "ref")]
    branch: Option<String>,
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
        let recorded = history::compare(reader, repo, &base.sha, &pull.base.sha)?;
        let on_branch = match recorded.status.as_str() {
            "ahead" => recorded.joins(&base.sha, &base.sha),
            // GitHub doesn't update the PR's base commit whenever the base
            // branch moves, so it can be older than the merge. The first parent
            // must then lie between it and what the base branch contains now.
            "behind" if recorded.joins(&base.sha, &pull.base.sha) => match &pull.base.branch {
                Some(branch) => history::is_on_branch(reader, repo, &base.sha, branch)?,
                None => false,
            },
            _ => false,
        };
        if !on_branch {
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

#[cfg(test)]
#[test]
fn one_slow_request_is_refused_before_the_check_runs_out_of_time() {
    let reader = Preflight {
        gh: PathBuf::new(),
        deadline: Instant::now() + Duration::from_secs(60),
        request_limit: Duration::from_millis(10),
    };
    let slow = |_: &[String]| {
        std::thread::sleep(Duration::from_millis(30));
        Ok("{}".to_owned())
    };
    let ((one, many), reads) = rename_guard::with_test_preflight_runner(slow, || {
        let paths = ["first".to_owned(), "second".to_owned()];
        (reader.get("first", &[]), reader.get_many(&paths, 1024))
    });
    assert_eq!(one.unwrap_err(), TIMED_OUT);
    assert_eq!(many.unwrap_err(), (0, TIMED_OUT.to_owned()));
    assert_eq!(reads, 2);
}
