//! Runs the approval check against GitHub's recorded reply shapes.
//!
//! `workflow-approval-replies.json` holds real replies. Directory listings,
//! blobs and trees are built here in GitHub's documented shape from short
//! workflow files, so each case can change a file and get matching object IDs.

use super::*;
use base64::Engine as _;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;

const REPO: &str = "cortexkit/aft";
const FORK: &str = "yiyi-wei/aft";
const HEAD: &str = "143e3db32cea86401ecfd0e1ef0c1c16d709860c";
const MERGE: &str = "894391606b8089cb9792347227802bba5255f9b8";
const TIP: &str = "4913b5a926b565742cbf74f1b5317246933fe029";
const BEFORE_TIP: &str = "561b6a28780f9b6108ecd0838e25c3c0cf34a1d2";
const TWO_BEFORE_TIP: &str = "dda17ff3b7c65c3f2ac29b93af26d9a6d5d9db3d";
const OTHER: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TESTS_RUN: u64 = 51043369923;
const BETA_RUN: u64 = 51043369301;

const HOSTED: &str = "on: pull_request\njobs: {unit: {runs-on: ubuntu-latest}}\n";
const SELF_HOSTED: &str = "on: pull_request\njobs: {unit: {runs-on: self-hosted}}\n";
const REUSABLE: &str = "on: workflow_call\njobs: {unit: {runs-on: ubuntu-latest}}\n";
const TESTS: &str = "on: pull_request\njobs:\n  e2e: {uses: ./.github/workflows/_e2e-suite.yml}\n  unit: {uses: ./.github/workflows/_unit-suite.yml}\n  sandbox: {uses: ./.github/workflows/sandbox-acceptance.yml}\n";
const NIGHTLY: &str =
    "on: {schedule: [{cron: '0 0 * * *'}]}\njobs: {soak: {runs-on: [self-hosted, mac-mini]}}\n";

type Files = BTreeMap<String, String>;

struct GitHub {
    replies: BTreeMap<String, Value>,
    /// Workflow files by `repository@commit`.
    files: BTreeMap<String, Files>,
    /// The default branch from its tip down its first-parent line, with the
    /// `.github` tree ID of each commit.
    base_line: Vec<(String, String)>,
    delay: Duration,
    reads: Vec<String>,
    /// Runs that are held from the second listing on.
    held_later: Option<Vec<u64>>,
}

thread_local! {
    static GITHUB: RefCell<Option<GitHub>> = const { RefCell::new(None) };
}

fn recorded() -> Value {
    serde_json::from_str(include_str!(
        "../../../fixtures/gh_shim/workflow-approval-replies.json"
    ))
    .unwrap()
}

fn main_files() -> Files {
    let mut files: Files = [
        ("tests.yml", TESTS),
        ("beta-pin-gate.yml", HOSTED),
        ("_e2e-suite.yml", REUSABLE),
        ("nightly-soak.yml", NIGHTLY),
    ]
    .map(|(name, text)| (name.to_owned(), text.to_owned()))
    .into();
    // Give each remaining file its own content, as in the real directory.
    for name in ["_unit-suite.yml", "sandbox-acceptance.yml"] {
        files.insert(name.into(), format!("name: {name}\n{REUSABLE}"));
    }
    for index in 0..24 {
        files.insert(
            format!("extra-{index}.yml"),
            format!("name: extra {index}\n{HOSTED}"),
        );
    }
    files
}

fn commit(sha: &str, parents: &[&str]) -> Value {
    let parents: Vec<_> = parents.iter().map(|sha| json!({ "sha": sha })).collect();
    json!({"sha": sha, "parents": parents})
}

fn comparison(status: &str, base: &str, merge_base: &str) -> Value {
    json!({
        "status": status,
        "base_commit": {"sha": base, "parents": []},
        "merge_base_commit": {"sha": merge_base, "parents": []},
        "total_commits": 0,
        "commits": [],
    })
}

impl GitHub {
    /// A contributor's open pull request whose Tests run is held for approval,
    /// built from GitHub's recorded replies.
    fn new() -> Self {
        let recorded = recorded();
        let mut github = Self {
            replies: BTreeMap::new(),
            files: BTreeMap::new(),
            base_line: Vec::new(),
            delay: Duration::ZERO,
            reads: Vec::new(),
            held_later: None,
        };
        let line = &recorded["base_line"]["data"]["repository"];
        for step in ["c0", "c1", "c2"] {
            github.base_line.push((
                line[step]["oid"].as_str().unwrap().into(),
                line[step]["file"]["oid"].as_str().unwrap().into(),
            ));
        }
        for (repo, sha) in [
            (FORK, HEAD),
            (REPO, MERGE),
            (REPO, TIP),
            (REPO, BEFORE_TIP),
            (REPO, TWO_BEFORE_TIP),
        ] {
            github.files.insert(format!("{repo}@{sha}"), main_files());
        }
        github.set(
            &format!("actions/runs/{TESTS_RUN}"),
            recorded["run_with_references"].clone(),
        );
        github.set(
            &format!("actions/runs/{BETA_RUN}"),
            recorded["run_without_references"].clone(),
        );
        github.set(
            &format!("commits/{MERGE}"),
            recorded["merge_commit"].clone(),
        );
        github.set("pulls/2013", recorded["pull"].clone());
        github.set(
            "git/ref/heads/main",
            json!({"ref": "refs/heads/main", "object": {"sha": TIP, "type": "commit"}}),
        );
        let list = "pulls?state=all&head=yiyi-wei:fix%2Fv2-footer-not-started&per_page=100";
        github.set(&format!("{list}&page=1"), recorded["pull_listing"].clone());
        github.set(&format!("{list}&page=2"), json!([]));
        github.set(&events(1), recorded["pull_events"].clone());
        github.set(&events(2), json!([]));
        github.set(&commit_pulls(1), json!([{"number": 2013}]));
        github.set(&commit_pulls(2), json!([]));
        github.held(&[TESTS_RUN]);
        github.starts_from(TIP);
        let empty = |key: &str| json!({"total_count": 0, key: []});
        github.set("actions/runners?per_page=100&page=1", empty("runners"));
        for (path, key) in [
            ("runner-groups?visible_to_repository=aft&", "runner_groups"),
            ("runners?", "runners"),
        ] {
            github.replies.insert(
                format!("orgs/cortexkit/actions/{path}per_page=100&page=1"),
                empty(key),
            );
        }
        github
    }

    /// The same pull request while only its run without references is held.
    fn without_references() -> Self {
        let mut github = Self::new();
        github.held(&[BETA_RUN]);
        github
    }

    fn set(&mut self, path: &str, reply: Value) {
        self.replies.insert(format!("repos/{REPO}/{path}"), reply);
    }

    fn at(&mut self, path: &str) -> &mut Value {
        self.replies
            .get_mut(&format!("repos/{REPO}/{path}"))
            .unwrap()
    }

    fn held(&mut self, runs: &[u64]) {
        let rows: Vec<_> = runs.iter().map(|id| json!({ "id": id })).collect();
        self.set(
            &format!("actions/runs?head_sha={HEAD}&status=action_required&per_page=100&page=1"),
            json!({"total_count": rows.len(), "workflow_runs": rows}),
        );
    }

    /// Makes the head one commit on top of `base`.
    fn starts_from(&mut self, base: &str) {
        self.pull_commits(base, &[commit(HEAD, &[base])]);
        let version = self
            .base_line
            .iter()
            .find(|(sha, _)| sha == base)
            .map_or_else(|| "0".repeat(40), |(_, version)| version.clone());
        self.head_tree(&version);
    }

    fn pull_commits(&mut self, fork_point: &str, commits: &[Value]) {
        let status = if fork_point == TIP {
            "ahead"
        } else {
            "diverged"
        };
        let mut reply = comparison(status, TIP, fork_point);
        reply["total_commits"] = json!(commits.len());
        reply["commits"] = json!(commits);
        self.set(&pull_comparison(), reply);
    }

    fn head_tree(&mut self, version: &str) {
        self.replies.insert(
            format!("repos/{FORK}/git/trees/{HEAD}"),
            json!({"sha": "a".repeat(40), "truncated": false, "tree": [
                {"path": ".github", "mode": "040000", "type": "tree", "sha": version},
                {"path": "crates", "mode": "040000", "type": "tree", "sha": "b".repeat(40)},
            ]}),
        );
    }

    fn write(&mut self, repo: &str, sha: &str, name: &str, text: &str) {
        self.files
            .get_mut(&format!("{repo}@{sha}"))
            .unwrap()
            .insert(name.into(), text.into());
    }

    fn write_pull(&mut self, name: &str, text: &str) {
        self.write(FORK, HEAD, name, text);
        self.write(REPO, MERGE, name, text);
    }

    fn reply(&mut self, args: &[String]) -> Result<String, String> {
        std::thread::sleep(self.delay);
        let path = args[1].as_str();
        self.reads.push(path.to_owned());
        if path == "graphql" && !self.replies.contains_key(path) {
            assert_eq!([&args[2], &args[4], &args[5]], ["-f", "--hostname", HOST]);
            return Ok(self.base_commits(&args[3]).to_string());
        }
        if path != "graphql" {
            assert_eq!(args[2..4], ["--hostname", HOST]);
        }
        if let Some(reply) = self.replies.get(path).cloned() {
            if path.contains("status=action_required") {
                if let Some(runs) = self.held_later.take() {
                    self.held(&runs);
                }
            }
            return match reply {
                Value::Null => Err("HTTP 404".into()),
                reply => Ok(reply.to_string()),
            };
        }
        let (repo, route) = path
            .strip_prefix("repos/")
            .and_then(|path| Some(path.split_at(path.match_indices('/').nth(1)?.0)))
            .unwrap_or_else(|| panic!("unexpected read {path}"));
        if let Some(id) = route.strip_prefix("/git/blobs/") {
            let text = self
                .files
                .values()
                .flat_map(BTreeMap::values)
                .find(|text| sources::blob_id(text.as_bytes()) == id)
                .unwrap_or_else(|| panic!("unknown blob {id}"));
            return Ok(blob(id, text).to_string());
        }
        if let Some(id) = route
            .strip_prefix("/git/trees/")
            .and_then(|route| route.strip_suffix("?recursive=1"))
        {
            return Ok(self.github_listing(id).to_string());
        }
        let (file, sha) = route
            .strip_prefix("/contents/.github/workflows")
            .and_then(|route| route.split_once("?ref="))
            .unwrap_or_else(|| panic!("unexpected read {path}"));
        let files = &self.files[&format!("{repo}@{sha}")];
        if let Some(name) = file.strip_prefix('/') {
            assert_eq!(args[4..], ["-H", "Accept: application/vnd.github.raw+json"]);
            return files.get(name).cloned().ok_or("HTTP 404".into());
        }
        let listing: Vec<_> = files
            .iter()
            .map(|(name, text)| {
                json!({
                    "name": name, "path": format!(".github/workflows/{name}"), "type": "file",
                    "size": text.len(), "sha": sources::blob_id(text.as_bytes()),
                })
            })
            .collect();
        Ok(json!(listing).to_string())
    }

    /// Everything below `.github` in the version with this tree ID.
    fn github_listing(&self, id: &str) -> Value {
        let (sha, _) = self
            .base_line
            .iter()
            .find(|(_, version)| version == id)
            .unwrap_or_else(|| panic!("unknown tree {id}"));
        let mut entries = vec![
            json!({"path": "actions", "mode": "040000", "type": "tree", "sha": OTHER}),
            json!({"path": "actions/setup.sh", "mode": "100644", "type": "blob", "sha": OTHER}),
            json!({"path": "workflows", "mode": "040000", "type": "tree", "sha": OTHER}),
        ];
        entries.extend(self.files[&format!("{REPO}@{sha}")].iter().map(|(name, text)| {
            json!({"path": format!("workflows/{name}"), "mode": "100644", "type": "blob", "sha": sources::blob_id(text.as_bytes())})
        }));
        json!({"sha": id, "truncated": false, "tree": entries})
    }

    fn base_commits(&self, query: &str) -> Value {
        assert!(query.contains("repository(owner:\"cortexkit\",name:\"aft\")"));
        let start = format!("object(expression:\"{TIP}~");
        let steps = query
            .split(&start)
            .skip(1)
            .map(|rest| rest.split_once('"').unwrap().0.parse::<usize>().unwrap());
        let commits: serde_json::Map<_, _> = steps
            .map(|step| {
                let commit = self.base_line.get(step).map(|(sha, version)| {
                    let parents: Vec<_> = self
                        .base_line
                        .get(step + 1)
                        .into_iter()
                        .map(|(sha, _)| json!({ "oid": sha }))
                        .collect();
                    json!({"oid": sha, "parents": {"nodes": parents}, "file": {"oid": version, "type": "tree"}})
                });
                (format!("c{step}"), json!(commit))
            })
            .collect();
        json!({"data": {"repository": commits}})
    }

    fn check(self, run_id: u64) -> (Result<(), String>, Vec<String>) {
        self.check_within(run_id, CHECK_BUDGET)
    }

    fn check_within(self, run_id: u64, budget: Duration) -> (Result<(), String>, Vec<String>) {
        let _guard = crate::test_env::gh_shim_state_guard();
        GITHUB.set(Some(self));
        let target = Target {
            repository: REPO.into(),
            run_id,
        };
        let (result, count) = rename_guard::with_test_preflight_runner(
            |args| GITHUB.with_borrow_mut(|github| github.as_mut().unwrap().reply(args)),
            || target.check(Instant::now() + budget),
        );
        let reads = GITHUB.take().unwrap().reads;
        assert_eq!(count, reads.len());
        (result, reads)
    }

    fn approves(self, run_id: u64) -> Vec<String> {
        let (result, reads) = self.check(run_id);
        assert_eq!(result, Ok(()), "{reads:#?}");
        reads
    }

    fn refuses(self, run_id: u64, reason: &str) -> Vec<String> {
        let (result, reads) = self.check(run_id);
        let error = result.expect_err(reason);
        assert!(error.contains(reason), "expected {reason:?}, got {error:?}");
        reads
    }

    fn unproven_run(self, sibling: u64, reason: &str) {
        self.refuses(
            BETA_RUN,
            &format!("held run {sibling}: {BAD_REVISION}: {reason}"),
        );
    }

    /// Refusals of a run for which no executed merge could be bounded.
    fn unproven(self, reason: &str) {
        self.refuses(BETA_RUN, &format!("{BAD_REVISION}: {reason}"));
    }
}

fn events(page: usize) -> String {
    format!("issues/2013/events?per_page=100&page={page}")
}

fn commit_pulls(page: usize) -> String {
    format!("commits/{HEAD}/pulls?per_page=100&page={page}")
}

fn pull_comparison() -> String {
    format!("compare/{TIP}...{HEAD}?per_page=100&page=1")
}

fn blob(id: &str, text: &str) -> Value {
    // GitHub breaks the encoded text into lines.
    let packed = base64::engine::general_purpose::STANDARD.encode(text);
    let lines: Vec<_> = packed
        .as_bytes()
        .chunks(60)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    json!({"sha": id, "size": text.len(), "encoding": "base64", "content": lines.join("\n") + "\n"})
}

#[test]
fn unchanged_workflows_are_each_downloaded_once() {
    let reads = GitHub::new().approves(TESTS_RUN);
    let downloads = |prefix: &str| reads.iter().filter(|path| path.contains(prefix)).count();
    assert_eq!(main_files().len(), 30);
    // The run's own four files are read at both commits before either directory
    // is listed. The other 26 are read once although two commits have them.
    assert_eq!(downloads("/contents/.github/workflows/"), 8);
    assert_eq!(downloads("/contents/.github/workflows?"), 2);
    assert_eq!(downloads("/git/blobs/"), 26);
    // Run, merge commit, pull request, three runner lists and the held runs,
    // which are listed again at the end.
    assert_eq!(reads.len(), 36 + 8);
}

#[test]
fn a_listing_without_blob_ids_saves_no_download() {
    let mut github = GitHub::new();
    let listing: Vec<_> = main_files()
        .keys()
        .map(|name| json!({"name": name, "path": format!(".github/workflows/{name}"), "type": "file"}))
        .collect();
    for (repo, sha) in [(FORK, HEAD), (REPO, MERGE)] {
        github.replies.insert(
            format!("repos/{repo}/contents/.github/workflows?ref={sha}"),
            json!(listing),
        );
    }
    // The same directory as in the test above. All 30 files are read at both
    // commits, one after another.
    assert_eq!(github.approves(TESTS_RUN).len(), 60 + 2 + 8);
}

#[test]
fn another_held_run_reuses_the_downloaded_workflows() {
    let mut github = GitHub::new();
    github.held(&[TESTS_RUN, BETA_RUN]);
    let reads = github.approves(TESTS_RUN);
    assert_eq!(
        reads
            .iter()
            .filter(|path| path.contains("/git/blobs/"))
            .count(),
        26
    );
}

#[test]
fn a_run_held_during_the_check_is_refused() {
    let mut github = GitHub::new();
    github.held_later = Some(vec![TESTS_RUN, BETA_RUN]);
    let reads = github.refuses(
        TESTS_RUN,
        &format!("held run {BETA_RUN} appeared during the check"),
    );
    assert!(reads.last().unwrap().contains("status=action_required"));

    let mut github = GitHub::new();
    github.held_later = Some(vec![BETA_RUN]);
    github.refuses(TESTS_RUN, "is missing from the held workflow run listing");

    // A run that isn't held any more was checked and needs no approval.
    let mut github = GitHub::new();
    github.held(&[TESTS_RUN, BETA_RUN]);
    github.held_later = Some(vec![TESTS_RUN]);
    github.approves(TESTS_RUN);
}

#[test]
fn a_changed_workflow_is_downloaded_and_checked() {
    let mut github = GitHub::new();
    let changed = format!("name: changed\n{HOSTED}");
    github.write_pull("extra-3.yml", &changed);
    let reads = github.approves(TESTS_RUN);
    let blob = format!(
        "repos/{FORK}/git/blobs/{}",
        sources::blob_id(changed.as_bytes())
    );
    assert_eq!(reads.iter().filter(|path| **path == blob).count(), 1);

    for (repo, sha, context) in [
        (FORK, HEAD, "at the run's head commit"),
        (REPO, MERGE, "at the run's executed merge commit"),
    ] {
        let mut github = GitHub::new();
        github.write(repo, sha, "extra-3.yml", SELF_HOSTED);
        github.refuses(
            TESTS_RUN,
            &format!("{context}: workflow \"extra-3.yml\": job \"unit\" runs on \"self-hosted\""),
        );
    }
}

#[test]
fn a_changed_reusable_workflow_is_downloaded_and_checked() {
    let mut github = GitHub::new();
    github.write_pull("_unit-suite.yml", &format!("name: changed\n{REUSABLE}"));
    github.approves(TESTS_RUN);
    for (repo, sha) in [(FORK, HEAD), (REPO, MERGE)] {
        let mut github = GitHub::new();
        github.write(
            repo,
            sha,
            "_unit-suite.yml",
            &REUSABLE.replace("ubuntu-latest", "self-hosted"),
        );
        github.refuses(
            TESTS_RUN,
            "workflow \"_unit-suite.yml\": job \"unit\" runs on \"self-hosted\"",
        );
    }
}

/// The check proves where jobs run, not what their steps do. A local action runs
/// on the runner of the job that uses it, so it can't move a job elsewhere.
#[test]
fn a_changed_local_action_does_not_change_where_jobs_run() {
    let uses = |runner: &str| {
        format!("on: pull_request\njobs: {{unit: {{runs-on: {runner}, steps: [{{uses: ./actions/setup}}]}}}}\n")
    };
    let mut github = GitHub::new();
    github.write_pull("extra-3.yml", &uses("ubuntu-latest"));
    let reads = github.approves(TESTS_RUN);
    assert!(!reads.iter().any(|path| path.contains("/actions/setup")));
    let mut github = GitHub::new();
    github.write_pull("extra-3.yml", &uses("self-hosted"));
    github.refuses(TESTS_RUN, "runs on \"self-hosted\"");
}

#[test]
fn a_blob_that_does_not_match_its_id_is_refused() {
    let id = sources::blob_id(format!("name: extra 3\n{HOSTED}").as_bytes());
    let path = format!("repos/{FORK}/git/blobs/{id}");
    let reason =
        "workflow \"extra-3.yml\": could not fetch the workflow file at the checked commit";
    let mut github = GitHub::new();
    github.replies.insert(path.clone(), blob(&id, HOSTED));
    github.refuses(TESTS_RUN, &format!("{reason}: its content does not match"));
    for (field, value) in [
        ("sha", json!(OTHER)),
        ("size", json!(1)),
        ("encoding", json!("none")),
    ] {
        let mut github = GitHub::new();
        let mut reply = blob(&id, &format!("name: extra 3\n{HOSTED}"));
        reply[field] = value;
        github.replies.insert(path.clone(), reply);
        github.refuses(TESTS_RUN, &format!("{reason}: invalid GitHub reply"));
    }
}

#[test]
fn a_file_read_before_the_listing_must_match_its_blob_id() {
    let mut github = GitHub::new();
    let listing: Vec<_> = main_files()
        .keys()
        .map(|name| json!({"name": name, "path": format!(".github/workflows/{name}"), "type": "file", "sha": OTHER}))
        .collect();
    github.replies.insert(
        format!("repos/{FORK}/contents/.github/workflows?ref={HEAD}"),
        json!(listing),
    );
    github.refuses(
        TESTS_RUN,
        "could not fetch the workflow file at the checked commit: its content does not match",
    );
}

#[test]
fn a_malformed_blob_id_is_refused() {
    let mut github = GitHub::new();
    github.replies.insert(
        format!("repos/{FORK}/contents/.github/workflows?ref={HEAD}"),
        json!([{"name": "tests.yml", "path": ".github/workflows/tests.yml", "type": "file", "sha": "../tests"}]),
    );
    github.refuses(
        TESTS_RUN,
        "cannot verify workflow directory entry \"tests.yml\"",
    );
}

#[test]
fn a_truncated_listing_is_refused() {
    let mut github = GitHub::new();
    let rows: Vec<_> = (0..1000)
        .map(|index| {
            let name = format!("{index}.yml");
            json!({"name": name, "path": format!(".github/workflows/{name}"), "type": "file", "sha": OTHER})
        })
        .collect();
    github.replies.insert(
        format!("repos/{REPO}/contents/.github/workflows?ref={MERGE}"),
        json!(rows),
    );
    github.refuses(
        TESTS_RUN,
        "the workflow directory listing may be incomplete",
    );

    let mut github = GitHub::without_references();
    let tree = format!("repos/{FORK}/git/trees/{HEAD}");
    github.replies.get_mut(&tree).unwrap()["truncated"] = json!(true);
    github.unproven("the head commit's tree listing is truncated");
}

#[test]
fn a_failed_download_is_refused() {
    let mut github = GitHub::new();
    let id = sources::blob_id(format!("name: extra 3\n{HOSTED}").as_bytes());
    let path = format!("repos/{FORK}/git/blobs/{id}");
    github.replies.insert(path.clone(), Value::Null);
    github.refuses(
        TESTS_RUN,
        &format!("at the run's head commit: workflow \"extra-3.yml\": could not fetch the workflow file at the checked commit: could not read {path}"),
    );
}

#[test]
fn a_slow_server_is_refused() {
    let mut github = GitHub::new();
    github.delay = Duration::from_millis(20);
    let (result, reads) = github.check_within(TESTS_RUN, Duration::from_millis(200));
    assert!(result.unwrap_err().ends_with(TIMED_OUT));
    assert!(reads.len() <= 11, "{reads:?}");
}

mod first_parent {
    use super::*;

    const OLDER_RUN: u64 = 50954621276;
    const OLDER_HEAD: &str = "1581d248a11a399fdaac0cce96d74addbe649896";
    const OLDER_MERGE: &str = "829cebf38f84170d62069bda250a382e44486c12";
    const FIRST_PARENT: &str = "be71c7b4a6123384286658532bb6f1229df3e993";
    const RECORDED_BASE: &str = "dddddddddddddddddddddddddddddddddddddddd";

    /// The run that was refused although its merge started from main: the base
    /// commit in the pull request was older than the merge's first parent.
    fn stale_base() -> GitHub {
        let recorded = recorded();
        let mut github = GitHub::new();
        github.set(
            &format!("actions/runs/{OLDER_RUN}"),
            recorded["older_run"].clone(),
        );
        github.set(
            &format!("commits/{OLDER_MERGE}"),
            recorded["older_merge_commit"].clone(),
        );
        github.at("pulls/2013")["head"]["sha"] = json!(OLDER_HEAD);
        github.at("pulls/2013")["base"]["sha"] = json!(RECORDED_BASE);
        github.set(
            &format!("compare/{FIRST_PARENT}...{RECORDED_BASE}?per_page=1"),
            comparison("behind", FIRST_PARENT, RECORDED_BASE),
        );
        github.set(&to_tip(), recorded["older_first_parent_comparison"].clone());
        github.set(
            &format!(
                "actions/runs?head_sha={OLDER_HEAD}&status=action_required&per_page=100&page=1"
            ),
            json!({"total_count": 1, "workflow_runs": [{"id": OLDER_RUN}]}),
        );
        github
            .files
            .insert(format!("{FORK}@{OLDER_HEAD}"), main_files());
        github
            .files
            .insert(format!("{REPO}@{OLDER_MERGE}"), main_files());
        github
    }

    fn to_tip() -> String {
        format!("compare/{TIP}...{FIRST_PARENT}?per_page=1")
    }

    #[test]
    fn far_behind_the_tip_is_on_the_base_branch() {
        // GitHub counted 270 commits between this first parent and the tip.
        assert_eq!(
            recorded()["older_first_parent_comparison"]["behind_by"],
            270
        );
        stale_base().approves(OLDER_RUN);
    }

    #[test]
    fn at_the_tip_needs_no_second_comparison() {
        let mut github = stale_base();
        github.at("git/ref/heads/main")["object"]["sha"] = json!(FIRST_PARENT);
        github.set(&to_tip(), Value::Null);
        github.approves(OLDER_RUN);
    }

    #[test]
    fn outside_the_base_branch_is_refused() {
        let reason = "the first parent is not on PR #2013's base branch history";
        for reply in [
            comparison("diverged", TIP, RECORDED_BASE),
            comparison("ahead", TIP, TIP),
            comparison("behind", TIP, RECORDED_BASE),
            comparison("behind", OTHER, FIRST_PARENT),
            // Contradicts itself: a commit ahead of the tip isn't its merge base.
            comparison("ahead", TIP, FIRST_PARENT),
        ] {
            let mut github = stale_base();
            github.set(&to_tip(), reply);
            github.refuses(OLDER_RUN, reason);
        }
        let mut github = stale_base();
        github.set(
            &format!("compare/{FIRST_PARENT}...{RECORDED_BASE}?per_page=1"),
            comparison("behind", FIRST_PARENT, OTHER),
        );
        github.refuses(OLDER_RUN, reason);
        let mut github = stale_base();
        github.at("pulls/2013")["base"]
            .as_object_mut()
            .unwrap()
            .remove("ref");
        github.refuses(OLDER_RUN, reason);
    }

    #[test]
    fn an_unclear_branch_tip_is_refused() {
        for (field, value) in [
            ("ref", json!("refs/heads/main-2")),
            ("object", json!({"sha": TIP, "type": "tag"})),
            ("object", json!({"sha": "main", "type": "commit"})),
        ] {
            let mut github = stale_base();
            github.at("git/ref/heads/main")[field] = value;
            github.refuses(OLDER_RUN, "invalid GitHub reply");
        }
    }
}

mod without_references {
    use super::*;

    /// The pull request started two merges before main's tip, and main changed
    /// `.github` once since then.
    fn behind_main() -> GitHub {
        let mut github = GitHub::without_references();
        github.starts_from(TWO_BEFORE_TIP);
        github
    }

    #[test]
    fn a_pull_request_without_workflow_changes_is_approved() {
        let reads = GitHub::without_references().approves(BETA_RUN);
        assert!(!reads.iter().any(|path| path.contains(MERGE)));

        let mut github = behind_main();
        let later = format!("name: later\n{HOSTED}");
        github.write(REPO, TIP, "beta-pin-gate.yml", &later);
        let reads = github.approves(BETA_RUN);
        let blob = format!(
            "repos/{REPO}/git/blobs/{}",
            sources::blob_id(later.as_bytes())
        );
        assert!(reads.contains(&blob));
        // The commit before the tip has the same `.github` tree as the tip.
        assert!(!reads
            .iter()
            .any(|path| path.contains("/contents/") && path.ends_with(BEFORE_TIP)));
    }

    #[test]
    fn a_changed_github_directory_is_refused() {
        let mut github = GitHub::without_references();
        github.head_tree(OTHER);
        github.unproven("the pull request changes .github");

        // Going back to an older main version is a change too: the merge would
        // undo main's newer version.
        let mut github = GitHub::without_references();
        let older = github.base_line[2].1.clone();
        github.head_tree(&older);
        github.unproven("the pull request changes .github");

        let mut github = GitHub::without_references();
        let tree = format!("repos/{FORK}/git/trees/{HEAD}");
        github.replies.get_mut(&tree).unwrap()["tree"][0]["type"] = json!("blob");
        github.unproven("the head commit has no .github directory");
    }

    #[test]
    fn every_later_base_version_is_checked() {
        for name in ["beta-pin-gate.yml", "extra-3.yml"] {
            let mut github = behind_main();
            github.write(REPO, BEFORE_TIP, name, SELF_HOSTED);
            github.write(REPO, TIP, name, SELF_HOSTED);
            github.refuses(
                BETA_RUN,
                &format!("workflow {name:?}: job \"unit\" runs on \"self-hosted\""),
            );
        }
        // An older version that a later commit undid could still be the merge's.
        let mut github = behind_main();
        github.base_line[1].1 = OTHER.into();
        github.write(REPO, BEFORE_TIP, "extra-3.yml", SELF_HOSTED);
        github.refuses(
            BETA_RUN,
            &format!("at base branch commit {BEFORE_TIP}: workflow \"extra-3.yml\""),
        );
    }

    #[test]
    fn jobs_of_a_later_base_version_are_compared_with_registered_runners() {
        let mut github = behind_main();
        let windows = HOSTED.replace("ubuntu-latest", "windows-2025");
        github.write(REPO, TIP, "extra-3.yml", &windows);
        github.set(
            "actions/runners?per_page=100&page=1",
            json!({"total_count": 1, "runners": [{"id": 1, "name": "ours", "labels": [{"name": "windows-2025"}]}]}),
        );
        github.refuses(BETA_RUN, "self-hosted runner \"ours\" has matching labels");
    }

    #[test]
    fn a_workflow_added_to_the_base_branch_later_is_refused() {
        let mut github = behind_main();
        github.write(REPO, TIP, "moved.yml", HOSTED);
        github.unproven("the base branch added workflow \"moved.yml\"");
    }

    #[test]
    fn any_path_added_below_github_later_is_refused() {
        let edited = |edit: fn(&mut Value)| {
            let mut github = behind_main();
            let id = github.base_line[0].1.clone();
            let mut tree = github.github_listing(&id);
            edit(&mut tree);
            github.set(&format!("git/trees/{id}?recursive=1"), tree);
            github
        };
        edited(|_| {}).approves(BETA_RUN);
        edited(|tree| {
            tree["tree"].as_array_mut().unwrap().push(
                json!({"path": "actions/moved.sh", "mode": "100644", "type": "blob", "sha": OTHER}),
            );
        })
        .unproven("the base branch added \".github/actions/moved.sh\"");
        // The path existed, but as a directory that a moved file can replace.
        edited(|tree| tree["tree"][0]["mode"] = json!("100644"))
            .unproven("the base branch added \".github/actions\"");
        edited(|tree| tree["truncated"] = json!(true))
            .unproven("a base branch .github listing is truncated");
        edited(|tree| tree["sha"] = json!(OTHER)).refuses(BETA_RUN, "invalid GitHub reply");
    }

    #[test]
    fn equal_github_versions_need_no_listing() {
        let reads = GitHub::without_references().approves(BETA_RUN);
        assert!(!reads.iter().any(|path| path.contains("recursive=1")));
    }

    /// GitHub starts these runs from the last merge it built, which can have an
    /// earlier head than the run shows.
    #[test]
    fn review_events_are_refused() {
        for event in ["pull_request_review", "pull_request_review_comment"] {
            let mut github = GitHub::without_references();
            github.at(&format!("actions/runs/{BETA_RUN}"))["event"] = json!(event);
            github.unproven(&format!("a {event} run can use a merge of an earlier head"));

            // With a recorded merge, the merge's own parents show its head.
            let mut github = GitHub::new();
            github.at(&format!("actions/runs/{TESTS_RUN}"))["event"] = json!(event);
            github.approves(TESTS_RUN);
        }
    }

    #[test]
    fn another_pull_request_with_the_head_commit_is_refused() {
        let mut github = GitHub::without_references();
        // On a later page, so the check must read all of them.
        github.set(&commit_pulls(2), json!([{"number": 2014}]));
        github.set(&commit_pulls(3), json!([]));
        github.unproven("the head commit is also in PR #2014");
        let mut github = GitHub::without_references();
        github.set(&commit_pulls(1), Value::Null);
        github.refuses(BETA_RUN, "could not read repos/cortexkit/aft/commits/");
    }

    #[test]
    fn a_run_older_than_its_pull_request_is_refused() {
        let list = "pulls?state=all&head=yiyi-wei:fix%2Fv2-footer-not-started&per_page=100&page=1";
        let run = format!("actions/runs/{BETA_RUN}");
        let created = recorded()["run_without_references"]["created_at"].clone();
        let mut github = GitHub::without_references();
        github.at(list)[0]["created_at"] = created;
        github.approves(BETA_RUN);
        for time in [
            json!("2026-12-16T04:51:39Z"),
            json!("yesterday"),
            Value::Null,
        ] {
            let mut github = GitHub::without_references();
            github.at(&run)["created_at"] = time;
            github.unproven("the run is older than PR #2013");
        }
        let mut github = GitHub::without_references();
        github.at(list)[0]["created_at"] = json!("2026-12-16");
        github.refuses(BETA_RUN, "invalid GitHub reply for PR #2013");
    }

    /// Two runs with the same head share the proof, but not what each says about
    /// its pull request.
    #[test]
    fn each_held_run_is_bound_to_the_pull_request() {
        let edits: [(&str, Value, &str); 2] = [
            (
                "created_at",
                json!("2026-12-16T04:51:39Z"),
                "the run is older than PR #2013",
            ),
            (
                "pull_requests",
                json!([{"number": 7}]),
                "run metadata does not list PR #2013",
            ),
        ];
        for (field, value, reason) in edits {
            let mut github = GitHub::without_references();
            let mut second = recorded()["run_without_references"].clone();
            second["id"] = json!(7);
            second[field] = value;
            github.set("actions/runs/7", second);
            github.held(&[BETA_RUN, 7]);
            github.unproven_run(7, reason);
        }
    }

    #[test]
    fn a_local_action_renamed_outside_github_is_not_part_of_the_check() {
        let mut github = GitHub::without_references();
        let tree = format!("repos/{FORK}/git/trees/{HEAD}");
        github.replies.get_mut(&tree).unwrap()["tree"][1]["path"] = json!("renamed-actions");
        github.approves(BETA_RUN);
    }

    #[test]
    fn several_merge_bases_are_refused() {
        let commits = [
            commit(OTHER, &[TWO_BEFORE_TIP]),
            commit(HEAD, &[OTHER, "e".repeat(40).as_str()]),
        ];
        let older = format!("compare/{TWO_BEFORE_TIP}...{}?per_page=1", "e".repeat(40));
        let mut github = behind_main();
        github.pull_commits(TWO_BEFORE_TIP, &commits);
        github.set(
            &older,
            comparison("behind", TWO_BEFORE_TIP, &"e".repeat(40)),
        );
        github.approves(BETA_RUN);
        for (status, base) in [("diverged", OTHER.to_owned()), ("behind", OTHER.to_owned())] {
            let mut github = behind_main();
            github.pull_commits(TWO_BEFORE_TIP, &commits);
            github.set(&older, comparison(status, TWO_BEFORE_TIP, &base));
            github.unproven("the pull request and the base branch have several merge bases");
        }
    }

    #[test]
    fn an_incomplete_commit_listing_is_refused() {
        let incomplete = "the pull request's commit listing is incomplete";
        let edits: [(&str, fn(&mut Value)); 7] = [
            (incomplete, |reply| reply["total_commits"] = json!(2)),
            (incomplete, |reply| reply["total_commits"] = json!(0)),
            (incomplete, |reply| {
                reply["commits"][0]["sha"] = json!(OTHER);
            }),
            (incomplete, |reply| {
                reply["commits"][0]["parents"][0]["sha"] = json!(OTHER);
            }),
            ("the pull request has too many commits to check", |reply| {
                reply["total_commits"] = json!(251);
            }),
            (
                "GitHub does not show where the pull request left the base branch",
                |reply| reply["status"] = json!("behind"),
            ),
            (
                "GitHub does not show where the pull request left the base branch",
                |reply| reply["base_commit"]["sha"] = json!(OTHER),
            ),
        ];
        for (reason, edit) in edits {
            let mut github = GitHub::without_references();
            edit(github.at(&pull_comparison()));
            github.unproven(reason);
        }
    }

    #[test]
    fn a_start_beside_the_base_branchs_own_line_is_refused() {
        // The commit is part of main, but main never pointed to it.
        let mut github = GitHub::without_references();
        github.starts_from(OTHER);
        github.unproven("the pull request did not start from the base branch's own line");

        let mut github = GitHub::without_references();
        github.base_line = (0..301)
            .map(|step| (format!("{step:040x}"), "f".repeat(40)))
            .collect();
        github.base_line[0].0 = TIP.into();
        let last = github.base_line[300].0.clone();
        github.starts_from(&last);
        github.unproven("the pull request did not start from a recent commit");
    }

    #[test]
    fn too_many_github_versions_are_refused() {
        let line = |versions: usize| {
            let mut github = GitHub::without_references();
            github.base_line = (0..=versions)
                .map(|step| (format!("{step:040x}"), format!("{:040x}", step + 1000)))
                .collect();
            github.base_line[0].0 = TIP.into();
            for (sha, _) in github.base_line.clone() {
                github.files.insert(format!("{REPO}@{sha}"), main_files());
            }
            let last = github.base_line[versions].0.clone();
            github.starts_from(&last);
            github
        };
        line(100).approves(BETA_RUN);
        line(101).unproven("the base branch has too many .github versions");
    }

    #[test]
    fn a_gap_in_the_base_branch_history_is_refused() {
        let mut github = GitHub::without_references();
        github.base_line[0].0 = OTHER.into();
        github.unproven("the base branch history has a gap");
    }

    #[test]
    fn an_unclear_base_branch_history_is_refused() {
        let reply = |edit: fn(&mut Value)| {
            let mut github = GitHub::without_references();
            let mut steps = serde_json::Map::new();
            for step in 0..100 {
                steps.insert(format!("c{step}"), Value::Null);
            }
            steps["c0"] = recorded()["base_line"]["data"]["repository"]["c0"].clone();
            let mut reply = json!({"data": {"repository": steps}});
            edit(&mut reply);
            github.replies.insert("graphql".into(), reply);
            github
        };
        reply(|_| {}).approves(BETA_RUN);
        reply(|reply| reply["errors"] = json!([{"message": "timeout"}]))
            .refuses(BETA_RUN, "invalid GitHub reply for the base branch history");
        reply(|reply| {
            let steps = reply["data"]["repository"].as_object_mut().unwrap();
            steps.remove("c99");
        })
        .refuses(BETA_RUN, "invalid GitHub reply for the base branch history");
        for file in [Value::Null, json!({"oid": OTHER, "type": "commit"})] {
            let mut github = reply(|_| {});
            github.replies.get_mut("graphql").unwrap()["data"]["repository"]["c0"]["file"] = file;
            github.unproven("a base branch commit has no .github directory");
        }
    }

    #[test]
    fn a_base_other_than_the_default_branch_is_refused() {
        let list = "pulls?state=all&head=yiyi-wei:fix%2Fv2-footer-not-started&per_page=100&page=1";
        let mut github = GitHub::without_references();
        github.at(list)[0]["base"]["ref"] = json!("release");
        github.unproven("PR #2013 is not based on the default branch");

        // A second pull request from the same branch could have started the run.
        let mut github = GitHub::without_references();
        let mut second = github.at(list)[0].clone();
        second["number"] = json!(2014);
        second["state"] = json!("closed");
        second["base"]["ref"] = json!("release");
        github.at(list).as_array_mut().unwrap().push(second.clone());
        github.unproven("PR #2014 is not based on the default branch");

        second["base"]["ref"] = json!("main");
        second["state"] = json!("open");
        let mut github = GitHub::without_references();
        github.at(list).as_array_mut().unwrap().push(second);
        github.set("issues/2014/events?per_page=100&page=1", json!([]));
        github.unproven("the run's head branch has several open PRs");
    }

    #[test]
    fn a_base_that_ever_changed_is_refused() {
        for event in [
            "base_ref_changed",
            "base_ref_force_pushed",
            "automatic_base_change_succeeded",
        ] {
            let mut github = GitHub::without_references();
            // On a later page, so the check must read all of them.
            github.set(&events(2), json!([{"id": 1, "event": event}]));
            github.set(&events(3), json!([]));
            github.unproven(&format!("PR #2013 has the event {event:?}"));
        }
        let mut github = GitHub::without_references();
        github.set(&events(1), Value::Null);
        github.refuses(
            BETA_RUN,
            "could not read repos/cortexkit/aft/issues/2013/events",
        );
        let mut github = GitHub::without_references();
        github.at(&events(1))[0]
            .as_object_mut()
            .unwrap()
            .remove("event");
        github.refuses(BETA_RUN, "invalid GitHub reply");
        let mut github = GitHub::without_references();
        for page in 1..=10 {
            github.set(&events(page), json!([{"id": page, "event": "labeled"}]));
        }
        github.refuses(BETA_RUN, "incomplete or inconsistent listing");
    }

    #[test]
    fn the_run_must_match_its_only_open_pull_request() {
        let list = "pulls?state=all&head=yiyi-wei:fix%2Fv2-footer-not-started&per_page=100&page=1";
        let edits: [(&str, fn(&mut Value)); 6] = [
            ("PR #2013 does not match the run's head and base", |pull| {
                pull["head"]["sha"] = json!(OTHER);
            }),
            ("PR #2013 does not match the run's head and base", |pull| {
                pull["head"]["repo"]["full_name"] = json!("yiyi-wei/other");
            }),
            ("PR #2013 does not match the run's head and base", |pull| {
                pull["head"]["repo"] = Value::Null;
            }),
            ("the pull request listing has other branches", |pull| {
                pull["head"]["label"] = json!("someone:fix/v2-footer-not-started");
            }),
            ("the pull request listing has other branches", |pull| {
                pull["head"]["ref"] = json!("main");
            }),
            ("the run's head branch has no open PR", |pull| {
                pull["state"] = json!("closed");
            }),
        ];
        for (reason, edit) in edits {
            let mut github = GitHub::without_references();
            edit(&mut github.at(list)[0]);
            github.unproven(reason);
        }
        let run = format!("actions/runs/{BETA_RUN}");
        let mut github = GitHub::without_references();
        github.at(&run)["head_branch"] = Value::Null;
        github.unproven("the run names no head branch");
        let mut github = GitHub::without_references();
        github.at(&run)["pull_requests"] = json!([{"number": 7}]);
        github.unproven("run metadata does not list PR #2013");
    }

    #[test]
    fn a_missing_list_is_not_an_empty_one() {
        let mut github = GitHub::without_references();
        github
            .at(&format!("actions/runs/{BETA_RUN}"))
            .as_object_mut()
            .unwrap()
            .remove("referenced_workflows");
        let (result, _) = github.check(BETA_RUN);
        assert_eq!(result.unwrap_err(), BAD_REVISION);
    }
}
