use super::api_rules::{starts_with_ignore_ascii_case, with_path_segments};
use super::{
    admin_tier_refusal_text, api_rule_matches_path, api_tuple, current_platform,
    dispatch_audited_bypass, operator_bypass_requested, platform_matches, refuse,
    refuse_bypass_bot_credentials, rename_guard, resolve_manifest, unclassified_refusal_text,
    unix_seconds, valid_repository_component, ApiRequestShape, Classification, Manifest,
    ManifestResolution, RefusalCode, StatePaths, Tier,
};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tree_sitter::Node;

mod api_input;
mod checks;
// Windows refuses fork run approval before any read.
#[cfg(all(test, not(windows)))]
mod fetch_tests;
mod history;
mod inventory;
mod preflight;
mod rerun;
mod runners;
mod sources;
mod triggers;

use preflight::Preflight;
use sources::Sources;

pub(super) const PATH_GLOB: &str = "/repos/*/*/actions/runs/*/approve";
const VERSION: u64 = 30;
const HOST: &str = "github.com";
// An ordinary check makes about 30 requests one after another and reads up to 30
// workflow files six at a time. Each can take a few seconds on a busy computer.
const CHECK_BUDGET: Duration = Duration::from_secs(180);
const TIMED_OUT: &str = "the workflow safety check timed out";
const MAX_REUSABLE_DEPTH: usize = 4;
const BAD_ARGV: &str = "use gh api --method POST repos/OWNER/REPO/actions/runs/ID/approve with an explicit repository and no other flags";
const REPOSITORY_ALIAS: &str =
    "numeric /repositories/ID aliases are not accepted; use repos/OWNER/REPO instead";
const BAD_METADATA: &str = "the run metadata does not identify a workflow file and immutable head commit in a GitHub repository";
const BAD_YAML: &str = "could not inspect the workflow YAML";
const BAD_REVISION: &str = "the run's referenced_workflows do not identify an immutable executed pull request merge commit";
const API_VALUES: &[(&str, &str)] = &[
    ("--method", "-X"),
    ("--field", "-F"),
    ("--raw-field", "-f"),
    ("--input", ""),
    ("--header", "-H"),
    ("--jq", "-q"),
    ("--template", "-t"),
    ("--cache", ""),
];

/// Refuse ambiguous or unsupported requests before command routing can mistake
/// a flag value for a verb and take an unrelated native passthrough path.
pub(super) fn refuse_unsafe_api(args: &[OsString]) -> Option<i32> {
    let api_args = possible_api_args(args)?;
    let mut routes = approval_routes(api_args);
    if routes.clone().any(|route| route == RepoRoute::NumericAlias) {
        return Some(refusal(REPOSITORY_ALIAS));
    }
    if args[0] != "api" && routes.next().is_some() {
        return Some(refusal(BAD_ARGV));
    }
    api_input::refusal(args, api_args).or_else(|| checks::refuse_rest_rerequest(api_args))
}

pub(super) fn guard_native(args: &[OsString], delegate: impl FnOnce(&[OsString]) -> i32) -> i32 {
    guard_native_with_approval(args, None, delegate)
}

fn guard_native_with_approval(
    args: &[OsString],
    approved: Option<&ApprovedPost>,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> i32 {
    // Let governance decide whether a GraphQL command is allowed at all. Only
    // a command about to use native gh needs the extra check on its document.
    if let Some(api_args) = possible_api_args(args) {
        if approval_routes(api_args).next().is_some()
            && !approved.is_some_and(|post| post.0 == args)
        {
            return refusal("the approval POST must pass the shim's workflow and runner checks");
        }
        if let Some(status) = api_input::refusal(args, api_args)
            .or_else(|| checks::refuse_graphql_rerequest(args, api_args))
        {
            return status;
        }
    }
    rerun::guard(args, delegate)
}

pub(super) fn targets_approval(args: &[OsString]) -> bool {
    args.first().is_some_and(|arg| arg == "api") && approval_routes(args).next().is_some()
}

fn approval_routes(api_args: &[OsString]) -> impl Iterator<Item = RepoRoute> + Clone + '_ {
    api_args[1..]
        .iter()
        .filter_map(|arg| approval_route(arg.to_str()?))
}

pub(super) fn is_approval_path(endpoint: &str) -> bool {
    approval_route(endpoint).is_some()
}

fn approval_route(endpoint: &str) -> Option<RepoRoute> {
    actions_route(endpoint, |kind, operation| {
        kind.eq_ignore_ascii_case("runs") && starts_with_ignore_ascii_case(operation, "approve")
    })
}

fn possible_api_args(args: &[OsString]) -> Option<&[OsString]> {
    // Detection is deliberately broader than the write parser. A leading
    // option's value can look like the verb; don't let that hide an API path.
    let first = args.first()?.to_str();
    if first.is_some_and(|arg| !arg.starts_with('-') && !arg.eq_ignore_ascii_case("api")) {
        return None;
    }
    let index = args.iter().position(|arg| {
        arg.to_str()
            .is_some_and(|arg| arg.eq_ignore_ascii_case("api"))
    })?;
    Some(&args[index..])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepoRoute {
    Named,
    NumericAlias,
}

fn repo_route(prefix: &[&str]) -> Option<RepoRoute> {
    match prefix {
        [.., repos, _, _] if repos.eq_ignore_ascii_case("repos") => Some(RepoRoute::Named),
        [.., repositories, _] if repositories.eq_ignore_ascii_case("repositories") => {
            Some(RepoRoute::NumericAlias)
        }
        _ => None,
    }
}

fn actions_route(
    endpoint: &str,
    matches_operation: impl Fn(&str, &str) -> bool,
) -> Option<RepoRoute> {
    with_path_segments(endpoint, |segments| match segments {
        [prefix @ .., actions, kind, _, operation]
            if actions.eq_ignore_ascii_case("actions") && matches_operation(kind, operation) =>
        {
            repo_route(prefix)
        }
        _ => None,
    })?
}

pub(super) fn classify(
    shape: &ApiRequestShape,
    manifest: &Manifest,
    platform: &str,
) -> Classification {
    if manifest.manifest_version < VERSION || shape.has_fields || shape.effective_method() != "POST"
    {
        return Classification::Unclassified;
    }
    manifest
        .api_rules
        .iter()
        .find(|rule| {
            rule.path_glob == PATH_GLOB
                && rule.method.eq_ignore_ascii_case("POST")
                && rule.tier == Tier::Admin
                && platform_matches(&rule.platform, platform)
                && api_rule_matches_path(rule, &shape.path)
        })
        .map_or(Classification::Unclassified, |rule| Classification::Admin {
            tuple: api_tuple(rule),
        })
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    now: u64,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> i32 {
    let target = match Target::parse(args) {
        Some(target) => target,
        None => return refusal(BAD_ARGV),
    };
    let args = target.post_argv();
    let (manifest, tuple) = match declared(&args, paths, now) {
        Ok(declared) => declared,
        Err(status) => return status,
    };
    if !operator_bypass_requested() {
        return refuse(RefusalCode::AdminTier, &admin_tier_refusal_text(&tuple));
    }
    if let Some(status) = refuse_bypass_bot_credentials(&manifest.detectors) {
        return status;
    }
    if let Err(reason) = target.check(Instant::now() + CHECK_BUDGET) {
        return refusal(&reason);
    }
    let approved = ApprovedPost(args);
    dispatch_audited_bypass(
        &approved.0,
        &tuple,
        Some(&target.repository),
        &manifest.detectors,
        paths,
        now,
        |args| match declared(args, paths, unix_seconds()) {
            Ok(_) => guard_native_with_approval(args, Some(&approved), delegate),
            Err(status) => status,
        },
    )
}

// Only the checked approval handler can authorize this exact argv for native gh.
struct ApprovedPost(Vec<OsString>);

#[cfg(test)]
mod seal_tests {
    use super::*;

    #[test]
    fn approval_seal_cannot_authorize_different_argv() {
        let (_guard, refusals) = crate::gh_shim::capture_refusals_for_test();
        let target = |run_id| Target {
            repository: "example/project".into(),
            run_id,
        };
        let approved = ApprovedPost(target(1).post_argv());
        assert_eq!(
            guard_native_with_approval(&approved.0, Some(&approved), |_| 17),
            17
        );
        let unrelated = target(2).post_argv();
        assert_eq!(
            guard_native_with_approval(&unrelated, Some(&approved), |_| panic!(
                "a mismatched POST reached native gh"
            )),
            crate::gh_shim::REFUSAL_EXIT_STATUS,
        );
        assert!(refusals.lock().unwrap()[0]
            .contains("the approval POST must pass the shim's workflow and runner checks"));
    }
}

fn declared(args: &[OsString], paths: &StatePaths, now: u64) -> Result<(Manifest, String), i32> {
    let ManifestResolution::Active(manifest) = resolve_manifest(paths, now) else {
        return Err(refusal(
            "a valid signed manifest declaring run approval is required",
        ));
    };
    match super::classify(args, &manifest, current_platform()) {
        Classification::Admin { tuple } => Ok((manifest, tuple)),
        _ => Err(refuse(
            RefusalCode::Unclassified,
            &unclassified_refusal_text(args, manifest.manifest_version),
        )),
    }
}

fn refusal(reason: &str) -> i32 {
    refuse(
        RefusalCode::WorkflowApprovalRefused,
        &format!("fork run approval refused: {reason}"),
    )
}

struct Target {
    repository: String,
    run_id: u64,
}

impl Target {
    fn parse(args: &[OsString]) -> Option<Self> {
        let (command, args) = args.split_first()?;
        if command != "api" {
            return None;
        }
        let mut method = None;
        let mut endpoint = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let arg = arg.to_str()?;
            let flag = match arg {
                "--method" | "-X" => Some(args.next()?.to_str()?),
                _ => arg.strip_prefix("--method=").or_else(|| {
                    arg.strip_prefix("-X")
                        .map(|value| value.strip_prefix('=').unwrap_or(value))
                }),
            };
            if let Some(value) = flag {
                if method.replace(value).is_some() {
                    return None;
                }
            } else if arg.starts_with('-') || endpoint.replace(arg).is_some() {
                return None;
            }
        }
        if !method?.eq_ignore_ascii_case("POST") {
            return None;
        }
        let endpoint = endpoint?;
        let endpoint = endpoint.strip_prefix('/').unwrap_or(endpoint);
        let parts: Vec<_> = endpoint.split('/').collect();
        let ["repos", owner, repo, "actions", "runs", id, "approve"] = parts.as_slice() else {
            return None;
        };
        if !valid_repository_component(owner)
            || !valid_repository_component(repo)
            || !id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let run_id = id.parse().ok().filter(|id| *id > 0)?;
        Some(Self {
            repository: format!("{owner}/{repo}"),
            run_id,
        })
    }

    fn run_path(&self) -> String {
        format!("repos/{}/actions/runs/{}", self.repository, self.run_id)
    }

    fn post_argv(&self) -> Vec<OsString> {
        [
            "api",
            "--method",
            "POST",
            &format!("{}/approve", self.run_path()),
            "--hostname",
            HOST,
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    fn check(&self, deadline: Instant) -> Result<(), String> {
        let reader = Preflight::new(deadline)?;
        let audit = Audit {
            repository: &self.repository,
            sources: Sources::new(&reader),
            reader: &reader,
            possible_bases: RefCell::default(),
        };
        let run = self.read_run(&reader, self.run_id)?;
        let mut jobs = Vec::new();
        let owner = audit.check_run(&run, &mut jobs)?;

        // Check all held runs for this SHA, even if a listing omits their PR
        // association. Each run must independently bind to its executed PR.
        let held = self.held_runs(&reader, &run.head_sha)?;
        for &id in held.iter().filter(|id| **id != self.run_id) {
            let mut check = || -> Result<(), String> {
                let sibling = self.read_run(&reader, id)?;
                if !sibling.head_sha.eq_ignore_ascii_case(&run.head_sha) {
                    return Err("its head SHA does not match the held run listing".into());
                }
                if audit.check_run(&sibling, &mut jobs)? != owner {
                    return Err("its PR names a different type of base repository owner".into());
                }
                Ok(())
            };
            check().map_err(|reason| format!("held run {id}: {reason}"))?;
        }
        let runners = inventory::read(&reader, &self.repository, owner)?;
        for (run_id, workflow, job, labels) in jobs {
            if let Some(runner) = runners.iter().find(|runner| runner.could_run(&labels)) {
                return Err(format!(
                    "run {run_id}, workflow {workflow:?}, job {job:?}: self-hosted runner {:?} has matching labels",
                    runner.name
                ));
            }
        }
        // The checks above can take minutes. A run that GitHub held meanwhile was
        // never checked, and approving this one could release it too.
        let now = self.held_runs(&reader, &run.head_sha)?;
        if let Some(id) = now.difference(&held).next() {
            return Err(format!("held run {id} appeared during the check"));
        }
        reader.check_time()
    }

    fn held_runs(&self, reader: &Preflight, head_sha: &str) -> Result<BTreeSet<u64>, String> {
        let path = format!(
            "repos/{}/actions/runs?head_sha={head_sha}&status=action_required",
            self.repository
        );
        let held = reader.pages::<RunId>(&path, "workflow_runs", Some(1000), |run| run.id)?;
        if !held.iter().any(|entry| entry.id == self.run_id) {
            return Err(format!(
                "run {} is missing from the held workflow run listing",
                self.run_id
            ));
        }
        Ok(held.into_iter().map(|entry| entry.id).collect())
    }

    fn read_run(&self, reader: &Preflight, id: u64) -> Result<Run, String> {
        let run: Run = reader.json(&format!("repos/{}/actions/runs/{id}", self.repository))?;
        if run.id != id {
            return Err(format!(
                "{BAD_METADATA}: the returned run ID does not match run {id}"
            ));
        }
        Ok(run)
    }
}

/// What one approval check has read so far. Held runs of one pull request share
/// most of their files, so later runs reuse what earlier ones verified.
struct Audit<'a> {
    repository: &'a str,
    reader: &'a Preflight,
    sources: Sources<'a>,
    possible_bases: RefCell<BTreeMap<String, Rc<history::PossibleBases>>>,
}

impl Audit<'_> {
    fn check_run(&self, run: &Run, jobs: &mut Vec<CheckedJob>) -> Result<inventory::Owner, String> {
        if !matches!(
            run.event.as_str(),
            "pull_request" | "pull_request_review" | "pull_request_review_comment"
        ) {
            return Err(format!(
                "run event {:?} is not a fork pull request event",
                run.event
            ));
        }
        // GitHub reports a fork run held for approval as status "completed"
        // with conclusion "action_required"; older replies put it in status.
        let waiting = run.status == "action_required"
            || (run.status == "completed" && run.conclusion.as_deref() == Some("action_required"));
        if !waiting {
            return Err(format!(
                "run status {:?} is not \"action_required\"",
                run.status
            ));
        }
        let name = workflow_name(&run.path).ok_or(BAD_METADATA)?;
        let fork =
            Revision::new(&run.head_repository.full_name, &run.head_sha).ok_or(BAD_METADATA)?;
        let at_head = |reason: String| format!("at the run's head commit: {reason}");
        let at_merge = |reason: String| format!("at the run's executed merge commit: {reason}");
        let head_graph = self
            .inspect(run.id, &fork, name, None, false, jobs)
            .map_err(at_head)?;

        // GitHub names the executed merge only next to a reusable workflow. An
        // empty list just selects this path. The checks here don't rely on it
        // being complete, because they follow every local call themselves.
        if run.referenced_workflows.as_ref().is_some_and(Vec::is_empty) {
            // A review event uses the last merge GitHub built. After a push that
            // conflicts with the base branch, that merge still has the previous
            // head, while the run already shows the new one.
            if run.event != "pull_request" {
                return Err(format!(
                    "{BAD_REVISION}: a {} run can use a merge of an earlier head",
                    run.event
                ));
            }
            let bases = self.possible_bases(run)?;
            bases.bind(run)?;
            self.inspect_revision(run.id, &fork, name, head_graph, jobs)
                .map_err(at_head)?;
            self.inspect_bases(run.id, &bases, name, jobs)?;
            return Ok(bases.owner);
        }

        let (executed, pull, references) = run.executed_revision(self.repository)?;
        let owner = preflight::bind_pull(self.reader, &executed, run, pull)?;
        let merge_graph = self
            .inspect(run.id, &executed, name, Some(&references), false, jobs)
            .map_err(at_merge)?;
        self.inspect_revision(run.id, &fork, name, head_graph, jobs)
            .map_err(at_head)?;
        self.inspect_revision(run.id, &executed, name, merge_graph, jobs)
            .map_err(at_merge)?;
        Ok(owner)
    }

    /// Checks one workflow and the local workflows it calls. Returns the called ones.
    fn inspect(
        &self,
        run_id: u64,
        revision: &Revision<'_>,
        name: &str,
        expected: Option<&BTreeSet<&str>>,
        only_releasable: bool,
        jobs: &mut Vec<CheckedJob>,
    ) -> Result<BTreeSet<String>, String> {
        let mut visited = BTreeSet::new();
        check_workflow(
            name,
            &|name: &str| self.sources.read(revision, name),
            &mut Vec::new(),
            &mut visited,
            expected,
            only_releasable,
            &mut |workflow, job, labels| {
                jobs.push((run_id, workflow.to_owned(), job.to_owned(), labels));
            },
        )?;
        self.reader.check_time()?;
        Ok(visited)
    }

    /// Checks the workflow files at `revision` that the run's own graph, already
    /// in `checked`, didn't reach.
    ///
    /// Approval can cover the head SHA, not just the runs we can already see, so
    /// this includes files that could be held even if no listed run names them yet.
    fn inspect_revision(
        &self,
        run_id: u64,
        revision: &Revision<'_>,
        name: &str,
        mut checked: BTreeSet<String>,
        jobs: &mut Vec<CheckedJob>,
    ) -> Result<(), String> {
        let files = self.sources.list(revision)?;
        self.sources.prefetch(revision)?;
        checked.insert(name.to_owned());
        for other in &files {
            if checked.insert(other.clone()) {
                checked.extend(self.inspect(run_id, revision, other, None, true, jobs)?);
            }
        }
        if !checked.is_subset(&files) {
            return Err("a checked workflow is missing from the workflow directory listing".into());
        }
        Ok(())
    }

    fn possible_bases(&self, run: &Run) -> Result<Rc<history::PossibleBases>, String> {
        let key = format!(
            "{}:{:?}@{}",
            run.head_repository.full_name, run.head_branch, run.head_sha
        );
        if let Some(bases) = self.possible_bases.borrow().get(&key) {
            return Ok(bases.clone());
        }
        let bases = Rc::new(history::possible_bases(self.reader, self.repository, run)?);
        self.possible_bases.borrow_mut().insert(key, bases.clone());
        Ok(bases)
    }

    /// Checks every version of the workflows that the run's merge can contain.
    fn inspect_bases(
        &self,
        run_id: u64,
        bases: &history::PossibleBases,
        name: &str,
        jobs: &mut Vec<CheckedJob>,
    ) -> Result<(), String> {
        let revision =
            |sha| Revision::new(self.repository, sha).ok_or_else(|| BAD_REVISION.to_owned());
        for sha in std::iter::once(&bases.fork_point).chain(&bases.later) {
            let at_base = |reason: String| format!("at base branch commit {sha}: {reason}");
            let revision = revision(sha)?;
            // List first, then read by blob ID: most files are the same as in a
            // version that was already read.
            self.sources.list(&revision).map_err(at_base)?;
            self.sources.prefetch(&revision).map_err(at_base)?;
            let graph = self
                .inspect(run_id, &revision, name, None, false, jobs)
                .map_err(at_base)?;
            self.inspect_revision(run_id, &revision, name, graph, jobs)
                .map_err(at_base)?;
        }
        Ok(())
    }
}

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err(TIMED_OUT.into());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    event: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    path: String,
    head_sha: String,
    #[serde(default)]
    head_branch: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    head_repository: HeadRepository,
    referenced_workflows: Option<Vec<ReferencedWorkflow>>,
    #[serde(default, deserialize_with = "present_pulls")]
    pull_requests: Option<Vec<PullNumber>>,
}

fn present_pulls<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<PullNumber>>, D::Error> {
    Vec::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct RunId {
    id: u64,
}

#[derive(Deserialize)]
struct PullNumber {
    number: u64,
}

#[derive(Deserialize)]
struct HeadRepository {
    full_name: String,
}

#[derive(Deserialize)]
struct ReferencedWorkflow {
    path: String,
    sha: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
    parents: Vec<Parent>,
}

#[derive(Deserialize)]
struct Parent {
    sha: String,
}

struct Revision<'a> {
    repository: &'a str,
    sha: &'a str,
}

#[derive(Deserialize)]
struct WorkflowEntry {
    name: String,
    path: String,
    #[serde(rename = "type")]
    kind: String,
    sha: Option<String>,
    submodule_git_url: Option<String>,
}

impl<'a> Revision<'a> {
    fn new(repository: &'a str, sha: &'a str) -> Option<Self> {
        let (owner, repo) = repository.split_once('/')?;
        (valid_repository_component(owner)
            && valid_repository_component(repo)
            && sha.len() == 40
            && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(Self { repository, sha })
    }

    fn key(&self) -> String {
        format!("{}@{}", self.repository, self.sha)
    }

    fn contents_path(&self, name: &str) -> String {
        format!(
            "repos/{}/contents/.github/workflows/{}?ref={}",
            self.repository,
            rename_guard::segment(name),
            self.sha,
        )
    }

    /// Lists the workflow files with their blob IDs, if GitHub sent them.
    fn workflows(&self, reader: &Preflight) -> Result<BTreeMap<String, Option<String>>, String> {
        let entries: Vec<WorkflowEntry> = reader.json(&format!(
            "repos/{}/contents/.github/workflows?ref={}",
            self.repository, self.sha
        ))?;
        // GitHub's Contents API stops at 1,000 entries. Never approve from a
        // directory listing that may have omitted workflow files.
        if entries.len() >= 1_000 {
            return Err("the workflow directory listing may be incomplete".into());
        }
        let mut files = BTreeMap::new();
        for entry in entries {
            if entry.path != format!(".github/workflows/{}", entry.name)
                || entry.name.is_empty()
                || entry.name.contains(['/', '\\'])
            {
                return Err("invalid workflow directory entry".into());
            }
            let lower = entry.name.to_ascii_lowercase();
            if lower.ends_with(".yml") || lower.ends_with(".yaml") {
                if entry.kind != "file"
                    || entry.submodule_git_url.is_some()
                    || workflow_filename(&entry.name).is_none()
                    || entry
                        .sha
                        .as_ref()
                        .is_some_and(|sha| Revision::new(self.repository, sha).is_none())
                    || files.insert(entry.name.clone(), entry.sha).is_some()
                {
                    return Err(format!(
                        "cannot verify workflow directory entry {:?}",
                        entry.name
                    ));
                }
            }
        }
        Ok(files)
    }
}

impl Run {
    fn executed_revision<'a>(
        &'a self,
        repository: &'a str,
    ) -> Result<(Revision<'a>, u64, BTreeSet<&'a str>), String> {
        // A local reusable workflow shares the caller's commit. GitHub records
        // its fully qualified path at that SHA and the pull request merge ref.
        // A branch name or the fork's head SHA does not bind the caller to that commit.
        let mut files = BTreeSet::new();
        let mut commit = None;
        for entry in self.referenced_workflows.as_deref().ok_or(BAD_REVISION)? {
            let (sha, git_ref, name) =
                entry.local_merge_reference(repository).ok_or_else(|| {
                    format!("{BAD_REVISION}: unbound reusable workflow {:?}", entry.path)
                })?;
            if commit.is_some_and(|(previous_sha, previous_ref)| {
                (sha, git_ref) != (previous_sha, previous_ref)
            }) {
                return Err(format!(
                    "{BAD_REVISION}: reusable workflows disagree on the revision"
                ));
            }
            commit = Some((sha, git_ref));
            files.insert(name);
        }
        let (sha, git_ref) = commit.ok_or(BAD_REVISION)?;
        let pull = git_ref
            .strip_prefix("refs/pull/")
            .and_then(|r| r.strip_suffix("/merge"))
            .and_then(positive_number)
            .ok_or(BAD_REVISION)?;
        Ok((
            Revision::new(repository, sha).ok_or(BAD_REVISION)?,
            pull,
            files,
        ))
    }
}

impl ReferencedWorkflow {
    fn local_merge_reference(&self, repository: &str) -> Option<(&str, &str, &str)> {
        let (path, suffix) = self.path.split_once('@')?;
        let (recorded_repo, workflow) = path.split_once("/.github/workflows/")?;
        let name = workflow_filename(workflow)?;
        let sha = self.sha.as_deref()?;
        let git_ref = self.git_ref.as_deref()?;
        let pull = git_ref.strip_prefix("refs/pull/")?.strip_suffix("/merge")?;
        (recorded_repo.eq_ignore_ascii_case(repository)
            && suffix == sha
            && Revision::new(repository, sha).is_some()
            && positive_number(pull).is_some())
        .then_some((sha, git_ref, name))
    }
}

fn positive_number(value: &str) -> Option<u64> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|id| *id > 0)
}

fn workflow_name(path: &str) -> Option<&str> {
    workflow_filename(path.strip_prefix(".github/workflows/")?)
}

fn workflow_filename(name: &str) -> Option<&str> {
    let stem = name
        .strip_suffix(".yml")
        .or_else(|| name.strip_suffix(".yaml"))?;
    (!stem.is_empty()
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)))
    .then_some(name)
}

fn check_workflow(
    name: &str,
    fetch: &impl Fn(&str) -> Result<Rc<str>, String>,
    parents: &mut Vec<String>,
    visited: &mut BTreeSet<String>,
    expected: Option<&BTreeSet<&str>>,
    only_releasable: bool,
    record: &mut impl FnMut(&str, &str, runners::Labels),
) -> Result<(), String> {
    let source = fetch(name).map_err(|reason| format!("workflow {name:?}: {reason}"))?;
    parents.push(name.to_owned());
    check_jobs(&source, only_releasable, |job, placement| {
        let called = match placement {
            Placement::Call(called) => called,
            Placement::Runner(labels) => {
                record(name, job, labels);
                return Ok(());
            }
        };
        if parents.iter().any(|parent| parent == called) {
            return Err(format!(
                "job {job:?}: reusable workflow cycle through {called:?}"
            ));
        }
        if parents.len() > MAX_REUSABLE_DEPTH {
            return Err(format!(
                "job {job:?}: reusable workflow depth exceeds {MAX_REUSABLE_DEPTH} at {called:?}"
            ));
        }
        if expected.is_some_and(|files| !files.contains(called)) {
            return Err(format!(
                "job {job:?}: reusable workflow {called:?} has no matching executed revision"
            ));
        }
        visited.insert(called.to_owned());
        check_workflow(called, fetch, parents, visited, expected, false, record)
            .map_err(|reason| format!("local reusable workflow called by job {job:?}: {reason}"))
    })
    .map_err(|reason| format!("workflow {name:?}: {reason}"))?;
    parents.pop();
    if parents.is_empty()
        && expected.is_some_and(|files| files.iter().any(|name| !visited.contains(*name)))
    {
        return Err(format!("{BAD_REVISION}: a recorded reusable workflow is absent from the caller's local workflow graph"));
    }
    Ok(())
}

type CheckedJob = (u64, String, String, runners::Labels);

enum Placement<'a> {
    Call(&'a str),
    Runner(runners::Labels),
}

fn check_jobs(
    source: &str,
    only_releasable: bool,
    mut check_placement: impl FnMut(&str, Placement<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .map_err(|_| BAD_YAML)?;
    let tree = parser.parse(source, None).ok_or(BAD_YAML)?;
    let root = tree.root_node();
    let documents = children(root);
    let [document] = documents.as_slice() else {
        return Err(BAD_YAML.into());
    };
    if root.has_error() || document.kind() != "document" {
        return Err(BAD_YAML.into());
    }
    let workflow = mapping(*document, source)?;
    if only_releasable && triggers::cannot_be_held(field(&workflow, "on"), source) {
        return Ok(());
    }
    let jobs = mapping(field(&workflow, "jobs").ok_or(BAD_YAML)?, source)?;
    if jobs.is_empty() {
        return Err(BAD_YAML.into());
    }
    for (job, value) in jobs {
        let bad_job = || format!("job {job:?}: {BAD_YAML}");
        let definition = mapping(value.ok_or_else(bad_job)?, source).map_err(|_| bad_job())?;
        if let Some((_, uses)) = definition
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("uses"))
        {
            let uses = uses.and_then(|node| rename_guard::yaml_scalar(node, source).ok());
            let called = uses
                .as_deref()
                .and_then(|path| workflow_name(path.strip_prefix("./")?));
            let called = called.ok_or_else(|| format!(
                "job {job:?} calls a reusable workflow that is not an inspectable local workflow: {uses:?}"
            ))?;
            if definition
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("runs-on"))
            {
                return Err(format!(
                    "job {job:?} declares both a reusable workflow and runs-on"
                ));
            }
            check_placement(&job, Placement::Call(called))?;
        } else {
            let runs_on = field(&definition, "runs-on")
                .ok_or_else(|| format!("job {job:?} does not specify an inspectable runs-on"))?;
            let labels = runners::check(&job, runs_on, &definition, source)?;
            check_placement(&job, Placement::Runner(labels))?;
        }
    }
    Ok(())
}

type Mapping<'a> = Vec<(String, Option<Node<'a>>)>;

fn mapping<'a>(node: Node<'a>, source: &str) -> Result<Mapping<'a>, String> {
    let pairs = rename_guard::yaml_pairs(node, source).map_err(|_| BAD_YAML)?;
    let mut keys = BTreeSet::new();
    // Case variants must not let another runs-on or jobs key shadow our choice.
    if pairs
        .iter()
        .any(|(key, _)| !keys.insert(key.to_ascii_lowercase()))
    {
        return Err(BAD_YAML.into());
    }
    Ok(pairs)
}

fn field<'a>(pairs: &Mapping<'a>, name: &str) -> Option<Node<'a>> {
    pairs
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|node| node.kind() != "comment")
        .collect()
}
