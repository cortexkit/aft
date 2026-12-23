use super::{
    inventory, preflight::Preflight, rename_guard, Commit, Parent, Revision, Run, BAD_REVISION,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

// Comparisons can carry the patches of up to 300 files.
pub(super) const MAX_COMPARISON_BYTES: u64 = 16 * 1024 * 1024;
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 10;
const MAX_PULL_COMMITS: usize = 250;
const MAX_BRANCH_POINTS: usize = 50;
const MAX_BASE_COMMITS: usize = 300;
const MAX_BASE_VERSIONS: usize = 100;

#[derive(Deserialize)]
pub(super) struct Comparison {
    pub(super) status: String,
    base_commit: Parent,
    merge_base_commit: Parent,
}

impl Comparison {
    /// Whether GitHub compared from `from` and found that `fork_point` is where
    /// the two histories separate.
    pub(super) fn joins(&self, from: &str, fork_point: &str) -> bool {
        self.base_commit.sha.eq_ignore_ascii_case(from)
            && self.merge_base_commit.sha.eq_ignore_ascii_case(fork_point)
    }
}

fn comparison_path(repo: &str, from: &str, to: &str) -> String {
    format!("repos/{repo}/compare/{from}...{to}?per_page=1")
}

pub(super) fn compare(
    reader: &Preflight,
    repo: &str,
    from: &str,
    to: &str,
) -> Result<Comparison, String> {
    reader.json_capped(&comparison_path(repo, from, to), MAX_COMPARISON_BYTES)
}

#[derive(Deserialize)]
struct Reference {
    #[serde(rename = "ref")]
    name: String,
    object: ReferencedObject,
}

#[derive(Deserialize)]
struct ReferencedObject {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

/// The commit a branch names now. Later questions use this commit, so a push
/// during the check can't change their meaning.
fn branch_tip(reader: &Preflight, repo: &str, branch: &str) -> Result<String, String> {
    let encoded: Vec<_> = branch.split('/').map(rename_guard::segment).collect();
    let path = format!("repos/{repo}/git/ref/heads/{}", encoded.join("/"));
    let reference: Reference = reader.json(&path)?;
    if reference.name != format!("refs/heads/{branch}")
        || reference.object.kind != "commit"
        || Revision::new(repo, &reference.object.sha).is_none()
    {
        return Err(format!("invalid GitHub reply for {path}"));
    }
    Ok(reference.object.sha)
}

/// Whether `commit` is part of what `branch` contains now. GitHub answers from
/// the whole commit graph, so the distance to the tip doesn't matter.
pub(super) fn is_on_branch(
    reader: &Preflight,
    repo: &str,
    commit: &str,
    branch: &str,
) -> Result<bool, String> {
    let tip = branch_tip(reader, repo, branch)?;
    if tip.eq_ignore_ascii_case(commit) {
        return Ok(true);
    }
    let history = compare(reader, repo, &tip, commit)?;
    Ok(history.status == "behind" && history.joins(&tip, commit))
}

/// Every version of `.github` that a pull request's executed merge can contain.
pub(super) struct PossibleBases {
    pub(super) owner: inventory::Owner,
    pull: u64,
    pull_created_at: String,
    /// Where the pull request left the base branch.
    pub(super) fork_point: String,
    /// One base branch commit for each later version of `.github`.
    pub(super) later: Vec<String>,
}

impl PossibleBases {
    /// Checks what one run says about its pull request. Runs with the same head
    /// share the rest of the proof, so this must be asked for each of them.
    pub(super) fn bind(&self, run: &Run) -> Result<(), String> {
        let number = self.pull;
        if run.pull_requests.as_ref().is_some_and(|pulls| {
            !pulls.is_empty() && !pulls.iter().any(|pull| pull.number == number)
        }) {
            return Err(unproven(format!("run metadata does not list PR #{number}")));
        }
        // An older run belongs to another pull request, whatever happened to it.
        let created = run.created_at.as_deref().filter(|time| is_timestamp(time));
        if created.is_none_or(|time| time < self.pull_created_at.as_str()) {
            return Err(unproven(format!("the run is older than PR #{number}")));
        }
        Ok(())
    }
}

/// Whether `value` has GitHub's fixed-width UTC form, which sorts by time.
fn is_timestamp(value: &str) -> bool {
    let form = b"0000-00-00T00:00:00Z";
    value.len() == form.len()
        && value.bytes().zip(form).all(|(byte, form)| match form {
            b'0' => byte.is_ascii_digit(),
            form => byte == *form,
        })
}

fn unproven(reason: impl std::fmt::Display) -> String {
    format!("{BAD_REVISION}: {reason}")
}

/// Bounds the executed merge of a run for which GitHub records no merge commit.
///
/// GitHub names the merge commit only through reusable workflows. The run, its
/// jobs and its workflow page show the head commit, and the pull request's
/// current merge commit is rebuilt whenever the base branch moves, so it can
/// differ from the one the run executes. Instead of guessing, this proves that
/// the pull request leaves `.github` as it was where it left the base branch.
/// Git then takes `.github` from the base side of the merge, whichever base
/// commit that was, and the caller checks every version it could have had.
///
/// The proof relies on two facts about the repository that the API can't show:
/// - The default branch is never force-pushed.
/// - Every commit it pointed to is on the first-parent line of its current tip.
///   GitHub's merge button and merge queue ensure this. A push of several
///   commits at once only adds versions to check. Pushing a merge whose first
///   parent isn't the old tip would break this: the old tip would then be on a
///   side line that is not checked.
pub(super) fn possible_bases(
    reader: &Preflight,
    repo: &str,
    run: &Run,
) -> Result<PossibleBases, String> {
    let pull = pull_base(reader, repo, run)?;
    let tip = branch_tip(reader, repo, &pull.base.branch)?;
    let fork_point = only_merge_base(reader, repo, &tip, &run.head_sha)?;
    let head_version = github_tree(reader, &run.head_repository.full_name, &run.head_sha)?;
    let mut versions = BTreeMap::new();
    let mut later = Vec::new();
    let mut commits = 0;
    let mut expected = tip.clone();
    loop {
        for commit in base_line(reader, repo, &tip, commits)? {
            let commit = commit.ok_or_else(|| {
                unproven("the pull request did not start from the base branch's own line")
            })?;
            if !commit.oid.eq_ignore_ascii_case(&expected) {
                return Err(unproven("the base branch history has a gap"));
            }
            let version = commit
                .file
                .filter(|file| file.kind == "tree")
                .ok_or_else(|| unproven("a base branch commit has no .github directory"))?
                .oid;
            if commit.oid.eq_ignore_ascii_case(&fork_point) {
                if !version.eq_ignore_ascii_case(&head_version) {
                    return Err(unproven("the pull request changes .github"));
                }
                later.retain(|sha| versions.get(sha) != Some(&version));
                let later_versions: Vec<_> = later.iter().map(|sha| &versions[sha]).collect();
                refuse_added_paths(reader, repo, &version, &later_versions)?;
                return Ok(PossibleBases {
                    owner: pull.base.repo.owner.kind,
                    pull: pull.number,
                    pull_created_at: pull.created_at,
                    fork_point,
                    later,
                });
            }
            if !versions.values().any(|known| *known == version) {
                if later.len() == MAX_BASE_VERSIONS {
                    return Err(unproven("the base branch has too many .github versions"));
                }
                versions.insert(commit.oid.clone(), version);
                later.push(commit.oid);
            }
            expected = commit
                .parents
                .nodes
                .into_iter()
                .next()
                .map(|parent| parent.oid)
                .unwrap_or_default();
            commits += 1;
        }
        if commits >= MAX_BASE_COMMITS {
            return Err(unproven(
                "the pull request did not start from a recent commit on the base branch's own line",
            ));
        }
    }
}

#[derive(Deserialize)]
struct ListedPull {
    number: u64,
    state: String,
    created_at: String,
    head: ListedHead,
    base: ListedBase,
}

#[derive(Deserialize)]
struct ListedHead {
    label: String,
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    repo: Option<super::HeadRepository>,
}

#[derive(Deserialize)]
struct ListedBase {
    #[serde(rename = "ref")]
    branch: String,
    repo: ListedRepo,
}

#[derive(Deserialize)]
struct ListedRepo {
    full_name: String,
    default_branch: String,
    owner: ListedOwner,
}

#[derive(Deserialize)]
struct ListedOwner {
    #[serde(rename = "type")]
    kind: inventory::Owner,
}

#[derive(Deserialize)]
struct CommitPull {
    number: u64,
}

#[derive(Deserialize)]
struct IssueEvent {
    event: String,
}

/// Finds the run's pull request and its base branch.
///
/// Without a merge reference the run doesn't name its pull request. A
/// contributor can open several from one branch and can change the base of each,
/// so none of them may ever have had a base other than the default branch.
fn pull_base(reader: &Preflight, repo: &str, run: &Run) -> Result<ListedPull, String> {
    let branch = run
        .head_branch
        .as_deref()
        .filter(|branch| !branch.is_empty())
        .ok_or_else(|| unproven("the run names no head branch"))?;
    let head_repo = &run.head_repository.full_name;
    let (head_owner, _) = head_repo.split_once('/').ok_or(super::BAD_METADATA)?;
    let pulls: Vec<ListedPull> = every_page(
        reader,
        &format!(
            "repos/{repo}/pulls?state=all&head={}:{}",
            rename_guard::segment(head_owner),
            rename_guard::segment(branch)
        ),
    )?;
    let label = format!("{head_owner}:{branch}");
    let mut open = None;
    for pull in &pulls {
        let base = &pull.base;
        // GitHub ignores a filter it can't read. Rows for another branch would
        // mean that this list doesn't answer the question.
        if !pull.head.label.eq_ignore_ascii_case(&label) || pull.head.branch != branch {
            return Err(unproven("the pull request listing has other branches"));
        }
        if !base.repo.full_name.eq_ignore_ascii_case(repo)
            || base.branch != base.repo.default_branch
        {
            return Err(unproven(format!(
                "PR #{} is not based on the default branch",
                pull.number
            )));
        }
        let events: Vec<IssueEvent> = every_page(
            reader,
            &format!("repos/{repo}/issues/{}/events", pull.number),
        )?;
        // Covers a base changed by hand or by GitHub, and a force-pushed base.
        if let Some(event) = events.iter().find(|event| {
            event.event.starts_with("base_ref_") || event.event == "automatic_base_change_succeeded"
        }) {
            return Err(unproven(format!(
                "PR #{} has the event {:?}",
                pull.number, event.event
            )));
        }
        if pull.state == "open" && open.replace(pull.number).is_some() {
            return Err(unproven("the run's head branch has several open PRs"));
        }
    }
    // The listing above finds pull requests by branch name. Ask by commit too, so
    // that one it misses can't be the one that started the run.
    let by_commit: Vec<CommitPull> = every_page(
        reader,
        &format!("repos/{repo}/commits/{}/pulls", run.head_sha),
    )?;
    if let Some(other) = by_commit
        .iter()
        .find(|found| !pulls.iter().any(|pull| pull.number == found.number))
    {
        return Err(unproven(format!(
            "the head commit is also in PR #{}",
            other.number
        )));
    }
    let open = open.ok_or_else(|| unproven("the run's head branch has no open PR"))?;
    let pull = pulls
        .into_iter()
        .find(|pull| pull.number == open)
        .ok_or(BAD_REVISION)?;
    let number = pull.number;
    if !is_timestamp(&pull.created_at) {
        return Err(format!("invalid GitHub reply for PR #{number}"));
    }
    if !pull.head.sha.eq_ignore_ascii_case(&run.head_sha)
        || !pull
            .head
            .repo
            .as_ref()
            .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(head_repo))
    {
        return Err(unproven(format!(
            "PR #{number} does not match the run's head and base"
        )));
    }
    Ok(pull)
}

/// Reads a list that has no total count. GitHub can leave rows out of a page
/// after cutting it, so only an empty page proves the end.
fn every_page<T: serde::de::DeserializeOwned>(
    reader: &Preflight,
    path: &str,
) -> Result<Vec<T>, String> {
    let separator = if path.contains('?') { '&' } else { '?' };
    let mut rows = Vec::new();
    for page in 1..=MAX_PAGES {
        let items: Vec<T> = reader.json_capped(
            &format!("{path}{separator}per_page={PAGE_SIZE}&page={page}"),
            MAX_COMPARISON_BYTES,
        )?;
        if items.is_empty() {
            return Ok(rows);
        }
        rows.extend(items);
    }
    Err(format!("incomplete or inconsistent listing for {path}"))
}

#[derive(Deserialize)]
struct PullCommits {
    #[serde(flatten)]
    comparison: Comparison,
    total_commits: usize,
    commits: Vec<Commit>,
}

/// Returns the merge base of the base branch's tip and the head if it is the
/// only one.
///
/// GitHub reports one merge base even if there are several. Every path from the
/// head into the base branch passes a parent of the pull request's own commits,
/// so there is only one if each such parent is the reported commit or older.
fn only_merge_base(
    reader: &Preflight,
    repo: &str,
    tip: &str,
    head: &str,
) -> Result<String, String> {
    let incomplete = || unproven("the pull request's commit listing is incomplete");
    let mut fork_point: Option<String> = None;
    let mut commits = BTreeMap::new();
    for page in 1.. {
        let reply: PullCommits = reader.json_capped(
            &format!("repos/{repo}/compare/{tip}...{head}?per_page={PAGE_SIZE}&page={page}"),
            MAX_COMPARISON_BYTES,
        )?;
        let base = &reply.comparison.merge_base_commit.sha;
        if !matches!(reply.comparison.status.as_str(), "ahead" | "diverged")
            || !reply
                .comparison
                .joins(tip, fork_point.as_ref().unwrap_or(base))
            || Revision::new(repo, base).is_none()
        {
            return Err(unproven(
                "GitHub does not show where the pull request left the base branch",
            ));
        }
        fork_point.get_or_insert_with(|| base.clone());
        if reply.total_commits > MAX_PULL_COMMITS {
            return Err(unproven("the pull request has too many commits to check"));
        }
        let expected = reply
            .total_commits
            .saturating_sub(commits.len())
            .min(PAGE_SIZE);
        if expected == 0 || reply.commits.len() != expected {
            return Err(incomplete());
        }
        for commit in reply.commits {
            if commits.insert(commit.sha, commit.parents).is_some() {
                return Err(incomplete());
            }
        }
        if commits.len() == reply.total_commits {
            break;
        }
    }
    let fork_point = fork_point.ok_or_else(incomplete)?;
    let mut parents: BTreeSet<&str> = commits
        .values()
        .flatten()
        .map(|parent| parent.sha.as_str())
        .filter(|parent| !commits.contains_key(*parent))
        .collect();
    if !commits.contains_key(head) || !parents.remove(fork_point.as_str()) {
        return Err(incomplete());
    }
    if parents.len() > MAX_BRANCH_POINTS {
        return Err(unproven("the pull request has too many merges to check"));
    }
    let paths: Vec<_> = parents
        .iter()
        .map(|parent| comparison_path(repo, &fork_point, parent))
        .collect();
    let replies = reader
        .get_many(&paths, MAX_COMPARISON_BYTES)
        .map_err(|(_, reason)| reason)?;
    for ((parent, path), reply) in parents.iter().zip(&paths).zip(replies) {
        let history: Comparison =
            serde_json::from_str(&reply).map_err(|_| format!("invalid GitHub reply for {path}"))?;
        if history.status != "behind" || !history.joins(&fork_point, parent) {
            return Err(unproven(
                "the pull request and the base branch have several merge bases",
            ));
        }
    }
    Ok(fork_point)
}

#[derive(Deserialize)]
struct Tree {
    sha: String,
    truncated: bool,
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// The tree ID of `.github`, which covers every file below it.
fn github_tree(reader: &Preflight, repo: &str, commit: &str) -> Result<String, String> {
    let root: Tree = reader.json(&format!("repos/{repo}/git/trees/{commit}"))?;
    if root.truncated {
        return Err(unproven("the head commit's tree listing is truncated"));
    }
    let mut entries = root
        .tree
        .into_iter()
        .filter(|entry| entry.path == ".github");
    match (entries.next(), entries.next()) {
        (Some(entry), None) if entry.kind == "tree" => Ok(entry.sha),
        _ => Err(unproven("the head commit has no .github directory")),
    }
}

/// Refuses if a later version of `.github` has a path that `original` lacks.
///
/// Git's merge follows renames. If the base branch moved a file into `.github`,
/// the merge adds the pull request's edits of the old file. If it moved a
/// directory there, the merge can also add new files that the pull request put in
/// the old directory. No base branch version shows either. The target of a move
/// is always a path that didn't exist where the pull request started.
fn refuse_added_paths(
    reader: &Preflight,
    repo: &str,
    original: &String,
    later: &[&String],
) -> Result<(), String> {
    if later.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = std::iter::once(original)
        .chain(later.iter().copied())
        .collect();
    let paths: Vec<_> = ids
        .iter()
        .map(|id| format!("repos/{repo}/git/trees/{id}?recursive=1"))
        .collect();
    let replies = reader
        .get_many(&paths, MAX_COMPARISON_BYTES)
        .map_err(|(_, reason)| reason)?;
    let mut known = None;
    for ((id, path), reply) in ids.iter().zip(&paths).zip(replies) {
        let tree: Tree = serde_json::from_str(&reply)
            .ok()
            .filter(|tree: &Tree| tree.sha.eq_ignore_ascii_case(id))
            .ok_or_else(|| format!("invalid GitHub reply for {path}"))?;
        if tree.truncated {
            return Err(unproven("a base branch .github listing is truncated"));
        }
        // Replacing a directory or link with a file frees its path for a move, so
        // the kind of object, the first half of Git's mode, is part of the name.
        let entries: BTreeSet<(String, String)> = tree
            .tree
            .into_iter()
            .map(|entry| (entry.path, entry.mode.chars().take(3).collect()))
            .collect();
        let known = known.get_or_insert_with(|| entries.clone());
        if let Some((added, _)) = entries.difference(known).next() {
            let added = match added.strip_prefix("workflows/") {
                Some(name) if super::workflow_filename(name).is_some() => {
                    format!("workflow {name:?}")
                }
                _ => format!("{:?}", format!(".github/{added}")),
            };
            return Err(unproven(format!(
                "the base branch added {added} after the pull request started from it"
            )));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct BaseLineReply {
    data: BaseLineData,
    errors: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct BaseLineData {
    repository: BTreeMap<String, Option<BaseCommit>>,
}

#[derive(Deserialize)]
struct BaseCommit {
    oid: String,
    parents: BaseParents,
    file: Option<BaseFile>,
}

#[derive(Deserialize)]
struct BaseParents {
    nodes: Vec<BaseParent>,
}

#[derive(Deserialize)]
struct BaseParent {
    oid: String,
}

#[derive(Deserialize)]
struct BaseFile {
    oid: String,
    #[serde(rename = "type")]
    kind: String,
}

/// Reads the next commits on the first-parent line below `tip`.
///
/// The REST history lists can't replace this. With a path they leave out
/// versions that a merge dropped, and without one they mix in side branches.
fn base_line(
    reader: &Preflight,
    repo: &str,
    tip: &str,
    skip: usize,
) -> Result<Vec<Option<BaseCommit>>, String> {
    let (owner, name) = repo.split_once('/').ok_or(super::BAD_METADATA)?;
    let mut query = format!("{{repository(owner:\"{owner}\",name:\"{name}\"){{");
    let steps = skip..skip + PAGE_SIZE;
    for step in steps.clone() {
        // In Git's revision syntax, ~N follows first parents only.
        write!(
            query,
            "c{step}:object(expression:\"{tip}~{step}\"){{...on Commit{{oid parents(first:2){{nodes{{oid}}}} file(path:\".github\"){{oid type}}}}}} "
        )
        .expect("writing to a string cannot fail");
    }
    query.push_str("}}");
    let description = "the base branch history";
    let reply = reader.command(
        &[
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "--hostname",
            super::HOST,
        ],
        description,
    )?;
    let invalid = || format!("invalid GitHub reply for {description}");
    let mut reply: BaseLineReply = serde_json::from_str(&reply).map_err(|_| invalid())?;
    if reply.errors.is_some() {
        return Err(invalid());
    }
    steps
        .map(|step| {
            reply
                .data
                .repository
                .remove(&format!("c{step}"))
                .ok_or_else(invalid)
        })
        .collect()
}
