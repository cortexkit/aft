use crate::process_spawn::CommandExt as _;
use std::fmt;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use serde_json::Value;

use super::model::{GithubDocument, GithubTimelineEvent};
use super::normalize::{normalize_structured_document, normalize_timeline_events};
use super::resource::{GithubResource, GithubResourceKind};

const ISSUE_JSON_FIELDS: &str = "number,title,state,author,createdAt,updatedAt,labels,assignees,milestone,body,reactionGroups,comments,url";
const PR_JSON_FIELDS: &str = "number,title,state,author,createdAt,updatedAt,labels,assignees,milestone,body,reactionGroups,comments,files,reviews,baseRefName,headRefName,reviewDecision,url";
const PR_REVIEW_COMMENTS_QUERY: &str = "query AftReadPullRequestReviewComments($owner: String!, $name: String!, $number: Int!, $cursor: String) { repository(owner: $owner, name: $name) { nameWithOwner pullRequest(number: $number) { number reviews(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } nodes { author { login } body state submittedAt comments(first: 100) { totalCount nodes { id author { login } body createdAt updatedAt isMinimized path line originalLine } } } } } } }";
/// Review pages (100 reviews each) fetched for inline comments. Past this the
/// rendered document says later reviews' inline comments are missing.
const MAX_REVIEW_PAGES: usize = 10;
const REVIEWS_PER_PAGE: usize = 100;

/// Request context passed to a structured GitHub fetcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GithubFetchRequest {
    pub resource: GithubResource,
    pub working_directory: PathBuf,
}

/// Fetches structured GitHub data. Implementations never return CLI display
/// text; the engine only accepts a normalized document from this interface.
pub trait GithubFetcher: Send + Sync {
    fn fetch(&self, request: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError>;

    fn fetch_diff(
        &self,
        _request: &GithubFetchRequest,
    ) -> Result<super::diff::GithubDiff, GithubReadError> {
        Err(GithubReadError::FetchFailed(
            "GitHub diff fetching is unavailable".to_string(),
        ))
    }
}

/// The typed failures returned by the GitHub read engine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GithubReadError {
    GithubReadDisabled,
    InvalidResource(String),
    InvalidCommentSelector(String),
    GithubCliMissing,
    FetchFailed(String),
    InvalidStructuredResponse(String),
    /// The live fetch was still running when the caller stopped waiting and
    /// no cached copy could stand in. The fetch continues in the background.
    Pending(String),
}

impl GithubReadError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::GithubReadDisabled => "gh_read_disabled",
            Self::InvalidResource(_) => "invalid_resource",
            Self::InvalidCommentSelector(_) => "invalid_comment_selector",
            Self::GithubCliMissing => "github_cli_missing",
            Self::FetchFailed(_) | Self::InvalidStructuredResponse(_) => "github_fetch_failed",
            Self::Pending(_) => "github_read_pending",
        }
    }

    pub fn invalid_resource(message: impl Into<String>) -> Self {
        Self::InvalidResource(message.into())
    }
}

impl fmt::Display for GithubReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GithubReadDisabled => formatter.write_str(
                "GitHub reads are disabled for this session. Ask the person to enable GitHub reads if you need to open this issue or pull request.",
            ),
            Self::InvalidResource(message)
            | Self::InvalidCommentSelector(message)
            | Self::FetchFailed(message)
            | Self::InvalidStructuredResponse(message)
            | Self::Pending(message) => formatter.write_str(message),
            Self::GithubCliMissing => formatter.write_str(
                "GitHub reads require the `gh` CLI. Install GitHub CLI and authenticate it with `gh auth login`.",
            ),
        }
    }
}

impl std::error::Error for GithubReadError {}

/// A subprocess result for the `gh` command seam.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GhCommandOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Error running `gh` before it produced a process result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GhCommandError {
    NotFound,
    Other(String),
}

/// Injectable `gh` runner. Fixture runners can assert the exact command and
/// request working directory without requiring a real GitHub installation.
pub trait GhCommandRunner: Send + Sync {
    fn run(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
    ) -> Result<GhCommandOutput, GhCommandError>;

    /// Unlike `run`, this must bound subprocess reads before allocating output.
    fn run_bounded(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
        byte_cap: usize,
    ) -> Result<(GhCommandOutput, bool), GhCommandError>;
}

/// Longest one `gh` command may run before it is killed. A `gh` stalled on a
/// connection would otherwise keep its read, and the thread that runs it,
/// alive indefinitely.
const GH_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Production runner that executes the bare `gh` command in the caller's
/// working directory so the CLI owns short-form repository resolution.
#[derive(Default)]
pub struct SystemGhCommandRunner;

impl GhCommandRunner for SystemGhCommandRunner {
    fn run(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
    ) -> Result<GhCommandOutput, GhCommandError> {
        let mut command = Command::new("gh");
        command.args(args).current_dir(working_directory);
        run_command(command, None, GH_COMMAND_TIMEOUT).map(|(output, _)| output)
    }

    fn run_bounded(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
        byte_cap: usize,
    ) -> Result<(GhCommandOutput, bool), GhCommandError> {
        let mut command = Command::new("gh");
        command.args(args).current_dir(working_directory);
        run_bounded_command(command, byte_cap)
    }
}

fn run_bounded_command(
    command: Command,
    byte_cap: usize,
) -> Result<(GhCommandOutput, bool), GhCommandError> {
    run_command(command, Some(byte_cap), GH_COMMAND_TIMEOUT)
}

enum PipeRead {
    Stdout(Result<Vec<u8>, GhCommandError>),
    Stderr(Result<Vec<u8>, GhCommandError>),
}

/// Run `command` with its output captured, `stdout` cut at `byte_cap` when
/// one is given, and the whole process tree killed if it is still running
/// after `timeout`. Returns the output and whether `stdout` was cut.
fn run_command(
    mut command: Command,
    byte_cap: Option<usize>,
    timeout: std::time::Duration,
) -> Result<(GhCommandOutput, bool), GhCommandError> {
    let deadline = std::time::Instant::now() + timeout;
    // No stdin: `gh` must fail rather than wait for an answer to a prompt.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::format::isolate_in_process_group(&mut command);
    let mut child = command.spawn_locked().map_err(command_error)?;
    let stdout_pipe = child.stdout.take().expect("piped gh stdout");
    let stderr_pipe = child.stderr.take().expect("piped gh stderr");
    let (sender, receiver) = std::sync::mpsc::channel();
    let stderr_sender = sender.clone();
    // Drain stderr concurrently so a diagnostic cannot block stdout. Its
    // own iterator is bounded; credentials are redacted by the fetcher.
    std::thread::spawn(move || {
        let _ = stderr_sender.send(PipeRead::Stderr(read_capped(stderr_pipe, 64 * 1024)));
    });
    // A lookahead byte distinguishes exact-cap EOF from real overflow.
    let stdout_limit = byte_cap.map_or(usize::MAX, |cap| cap.saturating_add(1));
    std::thread::spawn(move || {
        let _ = sender.send(PipeRead::Stdout(read_capped(stdout_pipe, stdout_limit)));
    });

    let timed_out = |child: &mut std::process::Child| {
        crate::format::kill_process_tree(child);
        let _ = child.wait();
        // The reader threads are not joined: a descendant that escaped the
        // kill could hold a pipe open, and they end when it closes.
        GhCommandError::Other(format!(
            "GitHub CLI did not finish within {}s and was stopped",
            timeout.as_secs()
        ))
    };
    let mut stdout = None;
    let mut stderr = None;
    let mut cap_hit = false;
    while stdout.is_none() || stderr.is_none() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match receiver.recv_timeout(left) {
            Ok(PipeRead::Stdout(mut read)) => {
                if let (Some(cap), Ok(bytes)) = (byte_cap, read.as_mut()) {
                    if bytes.len() > cap {
                        bytes.pop();
                        cap_hit = true;
                    }
                }
                if cap_hit || read.is_err() {
                    crate::format::kill_process_tree(&mut child);
                }
                stdout = Some(read);
            }
            Ok(PipeRead::Stderr(read)) => stderr = Some(read),
            Err(_) => return Err(timed_out(&mut child)),
        }
    }
    // Both pipes are closed, so the process is exiting; its status can lag
    // the close by a moment.
    let mut pause = std::time::Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(command_error)? {
            break status;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(timed_out(&mut child));
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(std::time::Duration::from_millis(50));
    };
    Ok((
        GhCommandOutput {
            success: status.success(),
            stdout: stdout.expect("stdout read")?,
            stderr: stderr.expect("stderr read")?,
        },
        cap_hit,
    ))
}

fn command_error(error: std::io::Error) -> GhCommandError {
    match error.kind() {
        std::io::ErrorKind::NotFound => GhCommandError::NotFound,
        _ => GhCommandError::Other(error.to_string()),
    }
}

fn read_capped(reader: impl Read, byte_cap: usize) -> Result<Vec<u8>, GhCommandError> {
    let mut bytes = Vec::new();
    reader
        .take(byte_cap as u64)
        .read_to_end(&mut bytes)
        .map_err(command_error)?;
    Ok(bytes)
}

/// Structured `gh issue view` / `gh pr view` fetcher.
///
/// The only parser after the subprocess boundary is JSON normalization. In
/// particular, stderr is used only to construct an actionable redacted error,
/// never to infer fields or repository selection.
pub struct GhCliFetcher<R = SystemGhCommandRunner> {
    runner: R,
}

impl GhCliFetcher<SystemGhCommandRunner> {
    pub fn system() -> Self {
        Self {
            runner: SystemGhCommandRunner,
        }
    }
}

impl<R> GhCliFetcher<R> {
    pub fn new(runner: R) -> Self {
        Self { runner }
    }
}

impl<R: GhCommandRunner> GithubFetcher for GhCliFetcher<R> {
    fn fetch(&self, request: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError> {
        let json = self.structured_json(
            &request.working_directory,
            &gh_view_args(&request.resource),
            request.resource.kind.data_label(),
        )?;
        let mut document = normalize_document(&request.resource, &json)?;
        let repository = document.repository.clone();
        let timeline = if request.resource.kind == GithubResourceKind::PullRequest {
            // These need only the repository, not each other, so a reader
            // waits for the slowest of them instead of for all three in turn.
            // Each one still reads its own pages one after the other.
            let (reviews, threads, timeline) = std::thread::scope(|scope| {
                let reviews =
                    scope.spawn(|| self.fetch_review_comment_sections(request, &repository));
                let threads = scope.spawn(|| self.fetch_review_threads(request, &repository));
                let timeline = self.fetch_timeline(request, &repository);
                (joined(reviews), joined(threads), timeline)
            });
            // Unlike thread state and timeline events, review comments are required.
            let (sections, reviews_fetched) = reviews?;
            document.review_comment_sections = sections;
            document.review_pages_cut_after = reviews_fetched;
            // Thread lookup is independent: a failed lookup must not hide comments.
            document.review_threads = threads.ok();
            timeline
        } else {
            self.fetch_timeline(request, &repository)
        };
        if let Some((events, capped)) = timeline {
            document.timeline = events;
            document.timeline_cut_at_bytes = capped.then_some(MAX_STRUCTURED_BYTES);
        } else {
            document.timeline_unavailable = true;
        }
        Ok(document)
    }

    fn fetch_diff(
        &self,
        request: &GithubFetchRequest,
    ) -> Result<super::diff::GithubDiff, GithubReadError> {
        super::diff::fetch_diff(&self.runner, request)
    }
}

fn joined<T>(branch: std::thread::ScopedJoinHandle<'_, T>) -> T {
    branch
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

impl<R: GhCommandRunner> GhCliFetcher<R> {
    /// The events that arrived, and whether the timeline was cut at
    /// [`MAX_STRUCTURED_BYTES`].
    fn fetch_timeline(
        &self,
        request: &GithubFetchRequest,
        repository: &str,
    ) -> Option<(Vec<GithubTimelineEvent>, bool)> {
        let args = gh_timeline_args(&request.resource, repository).ok()?;
        let (stdout, capped) = self
            .bounded_structured_output(&request.working_directory, &args)
            .ok()?;
        Some((parse_timeline_pages(&stdout, capped)?, capped))
    }

    /// Inline review comments, one section per review, following the review
    /// connection's pages up to [`MAX_REVIEW_PAGES`]. The second value is the
    /// number of reviews fetched when more pages were left unfetched.
    fn fetch_review_comment_sections(
        &self,
        request: &GithubFetchRequest,
        repository: &str,
    ) -> Result<(Vec<super::model::GithubReviewCommentSection>, Option<usize>), GithubReadError>
    {
        let mut sections = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 0..MAX_REVIEW_PAGES {
            let mut args = gh_pr_review_comments_args(&request.resource, repository)?;
            if let Some(cursor) = &cursor {
                args.extend(["-f".to_string(), format!("cursor={cursor}")]);
            }
            let json = self.structured_json(&request.working_directory, &args, "review comment")?;
            sections.extend(normalize_document(&request.resource, &json)?.review_comment_sections);
            let next = json
                .pointer("/data/repository/pullRequest/reviews/pageInfo")
                .filter(|info| info.get("hasNextPage").and_then(Value::as_bool) == Some(true))
                .and_then(|info| info.get("endCursor").and_then(Value::as_str))
                .filter(|next| !next.is_empty() && cursor.as_deref() != Some(*next));
            match next {
                None => break,
                Some(_) if page + 1 == MAX_REVIEW_PAGES => {
                    return Ok((sections, Some(MAX_REVIEW_PAGES * REVIEWS_PER_PAGE)));
                }
                Some(next) => cursor = Some(next.to_string()),
            }
        }
        Ok((sections, None))
    }

    /// Run one structured `gh` command, reading at most
    /// [`MAX_STRUCTURED_BYTES`] of its output. Returns the output and whether
    /// it reached that ceiling.
    fn bounded_structured_output(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
    ) -> Result<(Vec<u8>, bool), GithubReadError> {
        let (result, capped) = self
            .runner
            .run_bounded(working_directory, args, MAX_STRUCTURED_BYTES)
            .map_err(|error| match error {
                GhCommandError::NotFound => GithubReadError::GithubCliMissing,
                GhCommandError::Other(message) => GithubReadError::FetchFailed(format!(
                    "could not start GitHub CLI: {}",
                    redact_gh_error(&message)
                )),
            })?;
        // A process stopped at the ceiling need not exit successfully; the
        // caller reports the ceiling instead of a misleading `gh` failure.
        if !result.success && !capped {
            return Err(GithubReadError::FetchFailed(redact_gh_error(
                &best_gh_error(&result.stderr, &result.stdout),
            )));
        }
        Ok((result.stdout, capped))
    }

    /// Run a structured `gh` command whose output is one JSON document.
    /// `data_label` names the data in the error when the output is too large
    /// to parse ("issue", "pull request", "review comment").
    pub(super) fn structured_json(
        &self,
        working_directory: &std::path::Path,
        args: &[String],
        data_label: &str,
    ) -> Result<Value, GithubReadError> {
        let (stdout, capped) = self.bounded_structured_output(working_directory, args)?;
        if capped {
            return Err(GithubReadError::FetchFailed(format!(
                "GitHub {data_label} data reached the {MAX_STRUCTURED_BYTES}-byte fetch ceiling; no document returned."
            )));
        }
        parse_structured_json(&stdout)
    }
}

/// Most bytes AFT reads from one structured `gh` command. The read stops here
/// and `gh` is stopped, so a long-lived issue cannot make AFT buffer and parse
/// an unbounded response.
pub const MAX_STRUCTURED_BYTES: usize = 4 * 1024 * 1024;

fn parse_timeline_pages(stdout: &[u8], capped: bool) -> Option<Vec<GithubTimelineEvent>> {
    // Older GitHub CLI versions print one array per page, sometimes with
    // nothing between arrays. Since 2.31, `gh` can join the pages into one array.
    let mut pages = Vec::new();
    for page in serde_json::Deserializer::from_slice(stdout).into_iter::<Value>() {
        match page {
            Ok(page @ Value::Array(_)) => pages.push(page),
            Err(error) if capped && error.is_eof() => {
                if pages.is_empty() {
                    // The ceiling can cut a joined array before its closing bracket.
                    pages = complete_leading_array_elements(stdout);
                }
                break;
            }
            _ => return None,
        }
    }
    (capped || !pages.is_empty()).then(|| normalize_timeline_events(&Value::Array(pages)))
}

fn parse_structured_json(stdout: &[u8]) -> Result<Value, GithubReadError> {
    let json: Value = serde_json::from_slice(stdout).map_err(|error| {
        GithubReadError::InvalidStructuredResponse(format!(
            "GitHub CLI returned invalid structured JSON: {error}"
        ))
    })?;
    if json.get("success").and_then(Value::as_bool) == Some(false) {
        let underlying = json
            .get("error")
            .or_else(|| json.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("GitHub declined the resource request");
        return Err(GithubReadError::FetchFailed(redact_gh_error(underlying)));
    }
    if let Some(errors) = json.get("errors") {
        return Err(GithubReadError::FetchFailed(redact_gh_error(
            &errors.to_string(),
        )));
    }
    Ok(json)
}

/// The whole array or object elements at the start of a JSON array whose
/// text was cut off (`[{...},{...},{..`). The element the cut fell inside is
/// dropped. Only arrays and objects are kept: a cut scalar such as a number
/// could still parse, as the wrong value.
fn complete_leading_array_elements(bytes: &[u8]) -> Vec<Value> {
    let mut elements = Vec::new();
    let Some(mut rest) = bytes.trim_ascii_start().strip_prefix(b"[") else {
        return elements;
    };
    loop {
        rest = rest.trim_ascii_start();
        let mut values = serde_json::Deserializer::from_slice(rest).into_iter::<Value>();
        match values.next() {
            Some(Ok(value)) if value.is_array() || value.is_object() => elements.push(value),
            _ => return elements,
        }
        rest = rest[values.byte_offset()..].trim_ascii_start();
        match rest.strip_prefix(b",") {
            Some(after) => rest = after,
            None => return elements,
        }
    }
}

fn normalize_document(
    resource: &GithubResource,
    json: &Value,
) -> Result<GithubDocument, GithubReadError> {
    normalize_structured_document(resource, json).map_err(|error| {
        GithubReadError::InvalidStructuredResponse(format!(
            "GitHub returned an incomplete structured response: {}",
            redact_gh_error(&error.to_string())
        ))
    })
}

/// Build the exact structured-view invocation. Short forms intentionally omit
/// `-R`; explicit forms include it and are otherwise identical.
pub fn gh_view_args(resource: &GithubResource) -> Vec<String> {
    let fields = match resource.kind {
        GithubResourceKind::Issue => ISSUE_JSON_FIELDS,
        GithubResourceKind::PullRequest => PR_JSON_FIELDS,
    };
    let mut args = vec![
        resource.kind.command().to_string(),
        "view".to_string(),
        resource.number.to_string(),
    ];
    if let Some(repository) = &resource.repository {
        args.push("-R".to_string());
        args.push(repository.clone());
    }
    args.push("--json".to_string());
    args.push(fields.to_string());
    args
}

/// Build the paginated timeline request with the owner/repository resolved by
/// the initial resource lookup, expanding shorthand resource names first.
pub fn gh_timeline_args(
    resource: &GithubResource,
    resolved_repository: &str,
) -> Result<Vec<String>, GithubReadError> {
    let (owner, repository) = resolved_repository.split_once('/').ok_or_else(|| {
        GithubReadError::InvalidStructuredResponse(
            "GitHub structured response returned an invalid resolved repository".to_string(),
        )
    })?;
    if owner.is_empty() || repository.is_empty() || repository.contains('/') {
        return Err(GithubReadError::InvalidStructuredResponse(
            "GitHub structured response returned an invalid resolved repository".to_string(),
        ));
    }
    Ok(vec![
        "api".to_string(),
        format!(
            "repos/{owner}/{repository}/issues/{}/timeline?per_page=100",
            resource.number
        ),
        "--paginate".to_string(),
    ])
}

pub fn gh_pr_review_comments_args(
    resource: &GithubResource,
    resolved_repository: &str,
) -> Result<Vec<String>, GithubReadError> {
    if resource.kind != GithubResourceKind::PullRequest {
        return Err(GithubReadError::InvalidStructuredResponse(
            "review-comment query requested for a non-pull-request resource".to_string(),
        ));
    }
    let (owner, repository) = resolved_repository.split_once('/').ok_or_else(|| {
        GithubReadError::InvalidStructuredResponse(
            "GitHub structured response returned an invalid resolved repository".to_string(),
        )
    })?;
    if owner.is_empty() || repository.is_empty() || repository.contains('/') {
        return Err(GithubReadError::InvalidStructuredResponse(
            "GitHub structured response returned an invalid resolved repository".to_string(),
        ));
    }
    let number = i32::try_from(resource.number).map_err(|_| {
        GithubReadError::InvalidStructuredResponse(
            "GitHub resource number exceeds the GraphQL integer range".to_string(),
        )
    })?;
    let args = vec![
        "api".to_string(),
        "graphql".to_string(),
        "-f".to_string(),
        format!("query={PR_REVIEW_COMMENTS_QUERY}"),
        "-F".to_string(),
        format!("owner={owner}"),
        "-F".to_string(),
        format!("name={repository}"),
        "-F".to_string(),
        format!("number={number}"),
    ];
    Ok(args)
}

fn best_gh_error(stderr: &[u8], stdout: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    let stdout = String::from_utf8_lossy(stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    "GitHub CLI failed without an error message".to_string()
}

static GITHUB_TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+)")
        .expect("GitHub token redaction expression is valid")
});
static AUTHORIZATION_VALUE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)((?:authorization|token)\s*[:=]\s*)(?:(?:bearer|basic|token)\s+)?[^\s,;]+",
    )
    .expect("authorization redaction expression is valid")
});
static URL_USERINFO: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(//)[^/@\s]+@").expect("URL userinfo redaction expression is valid")
});

/// Redact ambient credentials while keeping GitHub's actionable authorization,
/// private-resource, and not-found diagnostics visible to the caller.
pub fn redact_gh_error(message: &str) -> String {
    // Remove URL credentials before matching token assignments; a userinfo
    // name such as x-access-token must not make that matcher eat the URL host.
    let with_userinfo = URL_USERINFO.replace_all(message, "${1}[redacted]@");
    let with_tokens = GITHUB_TOKEN.replace_all(&with_userinfo, "[redacted]");
    AUTHORIZATION_VALUE
        .replace_all(&with_tokens, "${1}[redacted]")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn exact_cap_stdout_is_not_truncated_but_overflow_is() {
        for (script, expected_cut) in [("printf abcd", false), ("printf abcde", true)] {
            let mut command = Command::new("/bin/sh");
            command.env_clear().args(["-c", script]);
            let (output, cut) = run_bounded_command(command, 4).unwrap();
            assert_eq!(output.stdout, b"abcd");
            assert_eq!(cut, expected_cut, "{script}");
            if !cut {
                assert!(output.success);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_still_running_at_its_timeout_is_killed() {
        // The background child keeps the output pipes open after the shell
        // itself is gone, as a hung helper of `gh` would.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30 & sleep 30"]);
        let started = std::time::Instant::now();
        let error = run_command(command, Some(1024), std::time::Duration::from_millis(300))
            .expect_err("a hung command must be stopped");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(&error, GhCommandError::Other(message) if message.contains("did not finish")),
            "{error:?}"
        );
    }

    #[test]
    fn authorization_schemes_do_not_leak_credentials() {
        for message in [
            "Authorization: Bearer secret-bearer; permission denied",
            "authorization=Basic secret-basic, permission denied",
            "Authorization: token secret-token\npermission denied",
        ] {
            let redacted = redact_gh_error(message);
            assert!(!redacted.contains("secret-"), "{redacted}");
            assert!(redacted.contains("permission denied"), "{redacted}");
        }
    }

    #[test]
    fn url_userinfo_does_not_leak_credentials() {
        for username in ["username", "x-access-token"] {
            let redacted = redact_gh_error(&format!(
                "https://{username}:secret-userinfo@github.com/owner/repo: permission denied",
            ));
            assert!(!redacted.contains("secret-userinfo"), "{redacted}");
            assert!(
                redacted.contains("github.com/owner/repo: permission denied"),
                "{redacted}"
            );
        }
    }

    #[test]
    fn bounded_reader_stops_at_the_iterator_ceiling() {
        struct CountingReader(usize);
        impl Read for CountingReader {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.0 += output.len();
                output.fill(b'x');
                Ok(output.len())
            }
        }
        let mut reader = CountingReader(0);
        assert_eq!(read_capped(&mut reader, 37).unwrap().len(), 37);
        assert_eq!(
            reader.0, 37,
            "must not read then discard the rest of gh output"
        );
    }
    use crate::github_read::resource::{GithubResource, GithubResourceKind};

    #[derive(Default)]
    struct FixtureRunner {
        calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
        /// Each output with a text that one argument of its command holds. The
        /// branches of a pull request read run at once, so only the outputs of
        /// one branch have an order.
        output: Mutex<Vec<(&'static str, Result<GhCommandOutput, GhCommandError>)>>,
    }

    impl GhCommandRunner for FixtureRunner {
        fn run(
            &self,
            working_directory: &std::path::Path,
            args: &[String],
        ) -> Result<GhCommandOutput, GhCommandError> {
            self.calls
                .lock()
                .unwrap()
                .push((working_directory.to_path_buf(), args.to_vec()));
            if let Some(flag) = args.iter().find(|arg| {
                arg.starts_with('-')
                    && !matches!(arg.as_str(), "-R" | "--json" | "--paginate" | "-f" | "-F")
            }) {
                return Ok(GhCommandOutput {
                    success: false,
                    stdout: Vec::new(),
                    stderr: format!("unknown flag: {flag}").into_bytes(),
                });
            }
            let mut outputs = self.output.lock().unwrap();
            let next = outputs
                .iter()
                .position(|(key, _)| args.iter().any(|argument| argument.contains(key)))
                .expect("unexpected GitHub call");
            outputs.remove(next).1
        }

        fn run_bounded(
            &self,
            working_directory: &std::path::Path,
            args: &[String],
            byte_cap: usize,
        ) -> Result<(GhCommandOutput, bool), GhCommandError> {
            let mut output = self.run(working_directory, args)?;
            let capped = output.stdout.len() >= byte_cap;
            output.stdout.truncate(byte_cap);
            Ok((output, capped))
        }
    }

    #[test]
    fn explicit_and_short_forms_differ_only_by_repo_flag() {
        let short = GithubResource {
            kind: GithubResourceKind::Issue,
            number: 1,
            repository: None,
            comment_selector: None,
            diff_path: None,
        };
        let explicit = GithubResource {
            repository: Some("owner/repo".to_string()),
            ..short.clone()
        };
        let short_args = gh_view_args(&short);
        let explicit_args = gh_view_args(&explicit);
        assert!(!short_args.iter().any(|argument| argument == "-R"));
        assert!(explicit_args
            .windows(2)
            .any(|pair| pair == ["-R", "owner/repo"]));

        let short_pr = GithubResource {
            kind: GithubResourceKind::PullRequest,
            ..short.clone()
        };
        let explicit_pr = GithubResource {
            repository: Some("owner/repo".to_string()),
            ..short_pr.clone()
        };
        let short_review_args = gh_pr_review_comments_args(&short_pr, "owner/repo").unwrap();
        assert!(!short_review_args.iter().any(|argument| argument == "-R"));
        let explicit_review_args = gh_pr_review_comments_args(&explicit_pr, "owner/repo").unwrap();
        assert!(
            !explicit_review_args.iter().any(|argument| argument == "-R"),
            "the GraphQL request resolves owner and repository from its variables"
        );
        assert!(short_review_args
            .iter()
            .any(|argument| argument.starts_with("query=query AftReadPullRequestReviewComments")));
    }

    fn issue_request() -> GithubFetchRequest {
        GithubFetchRequest {
            resource: GithubResource {
                kind: GithubResourceKind::Issue,
                number: 1,
                repository: None,
                comment_selector: None,
                diff_path: None,
            },
            working_directory: PathBuf::from("/fixture"),
        }
    }

    fn ok_output(stdout: Vec<u8>) -> Result<GhCommandOutput, GhCommandError> {
        Ok(GhCommandOutput {
            success: true,
            stdout,
            stderr: Vec::new(),
        })
    }

    fn issue_view() -> (&'static str, Result<GhCommandOutput, GhCommandError>) {
        (
            "--json",
            ok_output(br#"{"number":1,"title":"fixture","body":"issue body","url":"https://github.com/owner/repo/issues/1"}"#.to_vec()),
        )
    }

    #[test]
    fn timeline_read_keeps_events_from_separate_arrays_without_a_new_gh_flag() {
        let runner = FixtureRunner::default();
        *runner.output.lock().unwrap() = vec![
            issue_view(),
            (
                "/timeline?",
                ok_output(br#"[{"event":"closed"}][{"event":"reopened"}]"#.to_vec()),
            ),
        ];
        let document = GhCliFetcher::new(runner).fetch(&issue_request()).unwrap();
        assert_eq!(document.timeline[0].event, "closed");
        assert_eq!(document.timeline[1].event, "reopened");
        assert!(!document.has_fetch_gap());
    }

    #[test]
    fn unavailable_timeline_preserves_issue_body_and_pr_review_comments() {
        let issue = FixtureRunner::default();
        *issue.output.lock().unwrap() = vec![
            issue_view(),
            (
                "/timeline?",
                Ok(GhCommandOutput {
                    success: false,
                    stdout: Vec::new(),
                    stderr: b"HTTP 403".to_vec(),
                }),
            ),
        ];
        let pr = pr_outputs(vec![review_page("reviewer", "inline comment", None)]);
        let mut outputs = pr.output.lock().unwrap();
        outputs
            .iter_mut()
            .find(|(key, _)| *key == "/timeline?")
            .unwrap()
            .1 = ok_output(br#"[{"event":"closed"}] [{"event":"reopened""#.to_vec());
        drop(outputs);

        for (runner, request, retained_text) in [
            (issue, issue_request(), "issue body"),
            (pr, pr_request(), "inline comment"),
        ] {
            let document = GhCliFetcher::new(runner).fetch(&request).unwrap();
            assert!(document.timeline.is_empty());
            assert!(document.has_fetch_gap());
            let text = crate::github_read::render_document(&document);
            let warning = "Timeline couldn't be read; some discussion events are not shown.";
            assert_eq!(text.lines().filter(|line| *line == warning).count(), 1);
            assert!(text.contains(retained_text));
            let outline =
                super::super::render::render_outline_for_resource(&document, &request.resource);
            assert_eq!(outline.lines().filter(|line| *line == warning).count(), 1);
        }
    }

    #[test]
    fn a_timeline_past_the_fetch_ceiling_keeps_whole_pages_and_names_the_cut() {
        let event = json!({
            "event": "labeled",
            "created_at": "2026-09-03T05:05:00Z",
            "actor": { "login": "maintainer" },
            "label": { "name": "bug" },
            "padding": "p".repeat(500),
        });
        let page = serde_json::to_string(&vec![event; 100]).unwrap();
        let pages = 100;
        let timeline = page.repeat(pages);
        assert!(timeline.len() > MAX_STRUCTURED_BYTES);
        let runner = FixtureRunner::default();
        *runner.output.lock().unwrap() = vec![
            issue_view(),
            ("/timeline?", ok_output(timeline.into_bytes())),
        ];
        let document = GhCliFetcher::new(runner).fetch(&issue_request()).unwrap();
        assert_eq!(document.timeline_cut_at_bytes, Some(MAX_STRUCTURED_BYTES));
        assert!(document.has_fetch_gap());
        let kept = document.timeline.len();
        assert!(kept > 0 && kept < pages * 100 && kept % 100 == 0, "{kept}");
        assert!(crate::github_read::render_document(&document).contains(
            "Timeline incomplete: fetched 4194304 bytes, reaching the 4194304-byte ceiling; later events are not shown."
        ));
    }

    #[test]
    fn issue_data_past_the_fetch_ceiling_is_refused_not_parsed() {
        let runner = FixtureRunner::default();
        *runner.output.lock().unwrap() = vec![(
            "--json",
            ok_output(
                serde_json::to_vec(&json!({
                    "number": 1,
                    "title": "fixture",
                    "body": "b".repeat(MAX_STRUCTURED_BYTES),
                    "url": "https://github.com/owner/repo/issues/1"
                }))
                .unwrap(),
            ),
        )];
        let error = GhCliFetcher::new(runner)
            .fetch(&issue_request())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "GitHub issue data reached the 4194304-byte fetch ceiling; no document returned."
        );
    }

    #[test]
    fn cut_array_text_keeps_only_whole_leading_elements() {
        assert_eq!(
            complete_leading_array_elements(b" [[1],{\"a\":2}, [3, 4"),
            vec![json!([1]), json!({"a": 2})]
        );
        assert!(complete_leading_array_elements(b"[12").is_empty());
        assert!(complete_leading_array_elements(b"{}").is_empty());
    }

    #[test]
    fn a_joined_timeline_array_keeps_complete_events_if_cut() {
        let events = parse_timeline_pages(br#"[{"event":"closed"},{"event":"reop"#, true).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "closed");
    }

    fn pr_request() -> GithubFetchRequest {
        GithubFetchRequest {
            resource: GithubResource {
                kind: GithubResourceKind::PullRequest,
                ..issue_request().resource
            },
            working_directory: PathBuf::from("/fixture"),
        }
    }

    /// One page of the review-comment query: one review by `author` holding
    /// one inline comment `comment`.
    fn review_page(author: &str, comment: &str, next: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&json!({"data": {"repository": {
            "nameWithOwner": "owner/repo",
            "pullRequest": {"number": 1, "reviews": {
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
                "nodes": [{
                    "author": {"login": author},
                    "body": "",
                    "state": "COMMENTED",
                    "submittedAt": "2026-09-03T05:05:00Z",
                    "comments": {"totalCount": 1, "nodes": [{
                        "id": comment,
                        "author": {"login": author},
                        "body": comment,
                        "createdAt": "2026-09-03T05:05:00Z",
                        "isMinimized": false,
                        "path": "src/lib.rs",
                        "line": 1
                    }]}
                }]
            }}
        }}}))
        .unwrap()
    }

    fn pr_outputs(review_pages: Vec<Vec<u8>>) -> FixtureRunner {
        let runner = FixtureRunner::default();
        let mut outputs = vec![(
            "--json",
            ok_output(
                serde_json::to_vec(&json!({
                    "number": 1,
                    "title": "fixture",
                    "url": "https://github.com/owner/repo/pull/1"
                }))
                .unwrap(),
            ),
        )];
        outputs.extend(
            review_pages
                .into_iter()
                .map(|page| ("AftReadPullRequestReviewComments", ok_output(page))),
        );
        // Thread state is optional; a failed lookup is ignored.
        outputs.push((
            "AftReadReviewThreads",
            Err(GhCommandError::Other("no thread state".to_string())),
        ));
        outputs.push(("/timeline?", ok_output(b"[]".to_vec())));
        *runner.output.lock().unwrap() = outputs;
        runner
    }

    #[test]
    fn inline_comments_on_later_review_pages_are_fetched() {
        let runner = pr_outputs(vec![
            review_page("first-reviewer", "on page one", Some("cursor-1")),
            review_page("second-reviewer", "on page two", None),
        ]);
        let fetcher = GhCliFetcher::new(runner);
        let document = fetcher.fetch(&pr_request()).unwrap();
        let comments: Vec<_> = document
            .review_comment_sections
            .iter()
            .flat_map(|section| section.comments.iter().map(|comment| comment.body.as_str()))
            .collect();
        assert_eq!(comments, ["on page one", "on page two"]);
        assert_eq!(document.review_pages_cut_after, None);
        assert!(!document.has_fetch_gap());
        let calls = fetcher.runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(calls.iter().any(|(_, arguments)| arguments
            .iter()
            .any(|argument| argument == "cursor=cursor-1")));
    }

    #[test]
    fn failed_reviews_are_reported_before_a_failed_timeline() {
        let runner = pr_outputs(Vec::new());
        {
            let mut outputs = runner.output.lock().unwrap();
            outputs.retain(|(key, _)| *key != "/timeline?");
            for (key, message) in [
                ("AftReadPullRequestReviewComments", "reviews denied"),
                ("/timeline?", "timeline denied"),
            ] {
                outputs.push((key, Err(GhCommandError::Other(message.to_string()))));
            }
        }
        let error = GhCliFetcher::new(runner).fetch(&pr_request()).unwrap_err();
        assert!(error.to_string().contains("reviews denied"), "{error}");
    }

    #[test]
    fn a_pull_request_read_waits_for_its_independent_commands_together() {
        /// Holds each branch's command until all three are running, or until
        /// it is clear that they never will be.
        struct TogetherRunner {
            inner: FixtureRunner,
            running: Mutex<usize>,
            changed: std::sync::Condvar,
        }
        impl GhCommandRunner for TogetherRunner {
            fn run(
                &self,
                working_directory: &std::path::Path,
                args: &[String],
            ) -> Result<GhCommandOutput, GhCommandError> {
                self.inner.run(working_directory, args)
            }

            fn run_bounded(
                &self,
                working_directory: &std::path::Path,
                args: &[String],
                byte_cap: usize,
            ) -> Result<(GhCommandOutput, bool), GhCommandError> {
                if args[0] == "api" {
                    let mut running = self.running.lock().unwrap();
                    *running += 1;
                    self.changed.notify_all();
                    let (running, waited) = self
                        .changed
                        .wait_timeout_while(
                            running,
                            std::time::Duration::from_secs(20),
                            |running| *running < 3,
                        )
                        .unwrap();
                    drop(running);
                    assert!(!waited.timed_out(), "a command waited for another one");
                }
                self.inner.run_bounded(working_directory, args, byte_cap)
            }
        }

        let fetcher = GhCliFetcher::new(TogetherRunner {
            inner: pr_outputs(vec![review_page("reviewer", "a comment", None)]),
            running: Mutex::new(0),
            changed: std::sync::Condvar::new(),
        });
        let document = fetcher.fetch(&pr_request()).unwrap();
        assert_eq!(document.review_comment_sections.len(), 1);
        assert!(document.review_threads.is_none());
        assert_eq!(fetcher.runner.inner.calls.lock().unwrap().len(), 4);
        assert!(fetcher.runner.inner.output.lock().unwrap().is_empty());
    }

    #[test]
    fn review_pages_past_the_page_budget_are_named_as_missing() {
        let pages = (0..MAX_REVIEW_PAGES)
            .map(|page| {
                review_page(
                    &format!("reviewer-{page}"),
                    &format!("comment {page}"),
                    Some(&format!("cursor-{page}")),
                )
            })
            .collect();
        let document = GhCliFetcher::new(pr_outputs(pages))
            .fetch(&pr_request())
            .unwrap();
        assert_eq!(document.review_comment_sections.len(), MAX_REVIEW_PAGES);
        assert_eq!(document.review_pages_cut_after, Some(1000));
        assert!(document.has_fetch_gap());
        assert!(crate::github_read::render_document(&document).contains(
            "Review comments incomplete: only the first 1000 reviews were fetched; inline comments on later reviews are not shown."
        ));
    }

    #[test]
    fn fetcher_uses_structured_json_and_redacts_failures() {
        let runner = FixtureRunner::default();
        *runner.output.lock().unwrap() = vec![
            (
                "--json",
                ok_output(
                    serde_json::to_vec(&json!({
                        "number": 1,
                        "title": "fixture",
                        "url": "https://github.com/owner/repo/issues/1"
                    }))
                    .unwrap(),
                ),
            ),
            ("/timeline?", ok_output(b"[]".to_vec())),
        ];
        let fetcher = GhCliFetcher::new(runner);
        let request = GithubFetchRequest {
            resource: GithubResource {
                kind: GithubResourceKind::Issue,
                number: 1,
                repository: None,
                comment_selector: None,
                diff_path: None,
            },
            working_directory: PathBuf::from("/fixture"),
        };
        let document = fetcher.fetch(&request).unwrap();
        assert_eq!(document.repository, "owner/repo");

        let redacted = redact_gh_error("HTTP 401 token=ghp_secret github_pat_secret");
        assert!(!redacted.contains("secret"));
        assert!(redacted.contains("HTTP 401"));
    }
}
