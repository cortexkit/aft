//! Machine-parsed Git probes that keep "this is not a repository" separate from
//! failures whose meaning is uncertain (damaged metadata, broken refs, signals).
//!
//! Callers keep their own path decoding, canonicalization and error text; this
//! module only decides which failures may be treated as certain absence.

use crate::process_spawn::CommandExt as _;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Git exited normally and no repository marker is visible on disk.
    NotRepository,
    /// A verified repository whose current branch has no commit yet.
    NoCommit,
    /// Anything else, including damaged metadata and signal deaths.
    Other,
}

#[derive(Debug)]
pub enum ProbeError {
    Spawn(io::Error),
    Failed { kind: FailureKind, output: Output },
}

impl ProbeError {
    /// The shared budget ran out, possibly while verifying an unborn HEAD.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Spawn(error) if error.kind() == io::ErrorKind::TimedOut)
    }
}

/// A Git command whose diagnostics are always in the C locale.
pub fn command() -> Command {
    command_with_git_environment(true)
}

pub(crate) fn isolated_command() -> Command {
    command_with_git_environment(false)
}

fn command_with_git_environment(inherit_git: bool) -> Command {
    let mut builder = crate::effective_path::new_command("git");
    // These probes classify Git's diagnostic text, so an inherited translation
    // must not change it. Environment overrides go before `build` resolves
    // the executable against the child PATH.
    builder
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("LANGUAGE", "C");
    if !inherit_git {
        for (key, _) in std::env::vars_os() {
            if key
                .as_encoded_bytes()
                .get(..4)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"GIT_"))
            {
                builder.env_remove(key);
            }
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    TEST_CHILD_ENV.with(|overrides| {
        for (key, value) in overrides.borrow().iter() {
            builder.env(key, value);
        }
    });
    builder.build()
}

/// Preserve the probes' ordinary output and unbounded wait, while observing the
/// child on the calling thread. No new timeout or cancellation policy is added.
pub fn supervised_output(command: &mut Command) -> io::Result<Output> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_locked()?;
    supervise(child, None)
}

/// Collect the output of a Git child with piped output. One that runs longer
/// than `limit` is killed, and the error has the kind `TimedOut`.
///
/// Opening a folder can block for as long as macOS shows a permission question
/// or a disk doesn't answer. Without a limit, that also blocks everything that
/// waits behind the caller.
pub fn output_within(child: Child, limit: Duration) -> io::Result<Output> {
    supervise(child, Some(limit))
}

fn supervise(mut child: Child, limit: Option<Duration>) -> io::Result<Output> {
    let deadline = limit.map(|limit| (limit, Instant::now() + limit));
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let (closed, events) = std::sync::mpsc::channel();
    let drain = |mut pipe: Box<dyn Read + Send>, closed: std::sync::mpsc::Sender<()>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = closed.send(());
            result
        })
    };
    let stdout = drain(Box::new(stdout), closed.clone());
    let stderr = drain(Box::new(stderr), closed);
    let mut pipes = 2;
    let mut exit_poll = std::time::Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some((limit, _)) = deadline.filter(|(_, end)| Instant::now() >= *end) {
            let _ = child.kill();
            // A process that the kernel holds dies only when it's released, so
            // it's collected on a thread of its own. The output readers end
            // with it.
            std::thread::spawn(move || child.wait());
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Git didn't answer within {} seconds", limit.as_secs()),
            ));
        }
        // tool-provider CONTRACT.md §4.4: supervision is work even when Git
        // is silent. A stuck try_wait cannot emit from a separate timer.
        crate::tool_progress::report();
        let pause = std::time::Duration::from_millis(50);
        if pipes > 0 {
            match events.recv_timeout(pause) {
                Ok(()) => pipes -= 1,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => pipes = 0,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::sleep(exit_poll);
            exit_poll = (exit_poll * 2).min(pause);
        }
    };
    let joined = |thread: std::thread::JoinHandle<io::Result<Vec<u8>>>| {
        thread
            .join()
            .map_err(|_| io::Error::other("Git output reader panicked"))?
    };
    Ok(Output {
        status,
        stdout: joined(stdout)?,
        stderr: joined(stderr)?,
    })
}

/// `git rev-parse --show-toplevel`, run with `-C root` from AFT's own working
/// directory.
#[cfg(any(test, feature = "test-support"))]
pub fn toplevel(root: &Path) -> Result<Vec<u8>, ProbeError> {
    Probe::new(root, ChildDirectory::Inherited).run(&["rev-parse", "--show-toplevel"])
}

/// `git rev-parse --show-toplevel`, run with `root` as the child's working
/// directory. A relative or empty PATH entry then finds `git` relative to
/// `root`, as it does for any other command started in that folder.
pub fn toplevel_in_directory(root: &Path) -> Result<Vec<u8>, ProbeError> {
    Probe::new(root, ChildDirectory::Root).run(&["rev-parse", "--show-toplevel"])
}

/// Check the same repository discovery range without requiring a Git executable.
pub(crate) fn repository_marker_or_uncertainty_in_directory(root: &Path) -> bool {
    let probe = Probe::new(root, ChildDirectory::Root);
    repository_marker_or_uncertainty(root, &DiscoveryLimits::from_command(&probe.command()))
}

/// Check for a plain folder independently of Git, including after its budget
/// expires. Only definite marker absence counts, never the timeout itself.
#[doc(hidden)]
pub fn repository_absence_confirmed(root: &Path) -> bool {
    // Only the child discovery environment matters. Do not resolve Git's PATH:
    // even that can start a login-shell probe on first use.
    let probe = Probe::new(root, ChildDirectory::Inherited);
    let command = probe.in_directory(Command::new("git"));
    #[cfg(any(test, feature = "test-support"))]
    let command = TEST_CHILD_ENV.with(|overrides| {
        let mut command = command;
        command.envs(overrides.borrow().iter().cloned());
        command
    });
    const REDIRECTS: &[&str] = &[
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
    ];
    if REDIRECTS
        .iter()
        .any(|key| child_environment_value(&command, key).is_some())
    {
        return false;
    }
    let Ok(start) = std::fs::canonicalize(root) else {
        return false;
    };
    let limits = DiscoveryLimits::from_command(&command);
    start.is_dir() && !marker_in_discovery_range(comparable(start), &limits, true)
}

/// A probe run with `root` as the child's working directory; see
/// [`toplevel_in_directory`].
pub fn probe_in_directory(root: &Path, args: &[&str]) -> Result<Vec<u8>, ProbeError> {
    Probe::new(root, ChildDirectory::Root).run(args)
}

/// `git rev-list --max-parents=0 HEAD`, run with `-C root`. `spawned` grows by
/// the number of Git processes actually started, including the extra checks
/// that verify an unborn branch.
pub fn root_commits(root: &Path, spawned: &mut usize) -> Result<Vec<u8>, ProbeError> {
    commit_probe(root, spawned, None, ROOT_COMMITS)
}

/// Like [`root_commits`], sharing one deadline across all verification steps.
pub fn root_commits_until(
    root: &Path,
    spawned: &mut usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProbeError> {
    commit_probe(root, spawned, Some(deadline), ROOT_COMMITS)
}

/// Verify repository access and the current commit without walking its parents.
pub fn head_commit(root: &Path, spawned: &mut usize) -> Result<Vec<u8>, ProbeError> {
    commit_probe(root, spawned, None, HEAD_COMMIT)
}

/// Like [`head_commit`], within the caller's remaining identity budget.
pub fn head_commit_until(
    root: &Path,
    spawned: &mut usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProbeError> {
    commit_probe(root, spawned, Some(deadline), HEAD_COMMIT)
}

const ROOT_COMMITS: &[&str] = &["rev-list", "--max-parents=0", "HEAD"];
const HEAD_COMMIT: &[&str] = &["rev-parse", "--verify", "HEAD^{commit}"];

fn commit_probe(
    root: &Path,
    spawned: &mut usize,
    deadline: Option<Instant>,
    args: &[&str],
) -> Result<Vec<u8>, ProbeError> {
    let mut probe = Probe::new(root, ChildDirectory::Inherited);
    probe.deadline = deadline;
    let result = probe.run(args);
    *spawned += probe.spawned;
    result
}

/// Get the worktree and common Git directories without classifying failures.
pub fn worktree_dirs_until(root: &Path, deadline: Instant) -> io::Result<Output> {
    let mut probe = Probe::new(root, ChildDirectory::Inherited);
    probe.deadline = Some(deadline);
    probe.output([
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
    ])
}

/// Where a probe's Git child starts. The working directory decides how a
/// relative PATH entry resolves, so each caller keeps the choice it made
/// before these probes were shared.
#[derive(Clone, Copy)]
enum ChildDirectory {
    /// Inherit AFT's working directory and pass `-C root`.
    Inherited,
    /// Start the child in `root` itself.
    Root,
}

struct Probe<'a> {
    root: &'a Path,
    directory: ChildDirectory,
    spawned: usize,
    deadline: Option<Instant>,
}

impl<'a> Probe<'a> {
    fn new(root: &'a Path, directory: ChildDirectory) -> Self {
        Self {
            root,
            directory,
            spawned: 0,
            deadline: None,
        }
    }

    fn command(&self) -> Command {
        self.in_directory(command())
    }

    fn in_directory(&self, mut command: Command) -> Command {
        match self.directory {
            ChildDirectory::Inherited => {
                command.arg("-C").arg(self.root);
            }
            ChildDirectory::Root => {
                command.current_dir(self.root);
            }
        }
        command
    }

    fn output<I, S>(&mut self, args: I) -> io::Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        if let Some(deadline) = self.deadline {
            crate::git_revision::check_probe(deadline)?;
        }
        // Unavailable Git cannot attest repository absence. Do not launch the
        // developer-tools installer while trying to determine an identity.
        if !crate::developer_tools::git_usable() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::developer_tools::MISSING_DEVELOPER_TOOLS_REASON,
            ));
        }
        let mut command = self.command();
        command.args(args);
        if let Some(deadline) = self.deadline {
            return crate::git_revision::probe_output(&mut command, deadline, &mut self.spawned);
        }
        let output = supervised_output(&mut command)?;
        self.spawned += 1;
        Ok(output)
    }

    fn run(&mut self, args: &[&str]) -> Result<Vec<u8>, ProbeError> {
        let output = self.output(args).map_err(ProbeError::Spawn)?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        // Read the discovery limits from the same environment the Git child
        // received, not from AFT's own process environment.
        let limits = DiscoveryLimits::from_command(&self.command());
        let root = self.root;
        let result = classify_failure(root, &limits, args, output, || {
            match self.unborn_head() {
                Err(error)
                    if self.deadline.is_some()
                        && matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                        ) =>
                {
                    Err(ProbeError::Spawn(error))
                }
                // Any other failure to verify still leaves the original fatal
                // diagnostic intact and cannot establish an unborn branch.
                verified => Ok(verified.unwrap_or(false)),
            }
        });
        // Discovery and loose-ref checks can also consume the remaining budget.
        if let Some(deadline) = self.deadline {
            crate::git_revision::check_probe(deadline).map_err(ProbeError::Spawn)?;
        }
        result
    }
}

/// Where Git's upward repository search stops, read from a child environment.
struct DiscoveryLimits {
    /// Resolved `GIT_CEILING_DIRECTORIES` entries.
    ceilings: Vec<PathBuf>,
    /// Without `GIT_DISCOVERY_ACROSS_FILESYSTEM`, Git stops at a device change.
    one_filesystem: bool,
}

impl DiscoveryLimits {
    fn from_command(command: &Command) -> Self {
        Self {
            ceilings: ceiling_directories(
                child_environment_value(command, "GIT_CEILING_DIRECTORIES").as_deref(),
            ),
            one_filesystem: !child_environment_value(command, "GIT_DISCOVERY_ACROSS_FILESYSTEM")
                .as_deref()
                .is_some_and(git_env_bool),
        }
    }
}

/// The value `key` has in the child: an explicit override on the command, or
/// otherwise the inherited process value.
fn child_environment_value(command: &Command, key: &str) -> Option<OsString> {
    for (name, value) in command.get_envs() {
        if name == OsStr::new(key) {
            return value.map(OsStr::to_os_string);
        }
    }
    std::env::var_os(key)
}

/// Git's boolean environment parsing: true/yes/on or a non-zero number.
/// Values Git would reject make Git fail with another message first.
fn git_env_bool(value: &OsStr) -> bool {
    let value = value.to_string_lossy().to_ascii_lowercase();
    match value.as_str() {
        "true" | "yes" | "on" => true,
        "false" | "no" | "off" | "" => false,
        number => number.parse::<i64>().map_or(true, |number| number != 0),
    }
}

/// Parse `GIT_CEILING_DIRECTORIES` the way Git does: path-separator delimited,
/// relative entries ignored, entries resolved through symlinks (an entry that
/// cannot be resolved is dropped), and every entry after an empty one taken
/// literally without symlink resolution.
fn ceiling_directories(value: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(value) = value else {
        return Vec::new();
    };
    let mut resolve = true;
    let mut ceilings = Vec::new();
    for entry in std::env::split_paths(value) {
        if entry.as_os_str().is_empty() {
            resolve = false;
            continue;
        }
        if !entry.is_absolute() {
            continue;
        }
        let ceiling = if resolve {
            match std::fs::canonicalize(&entry) {
                Ok(resolved) => comparable(resolved),
                Err(_) => continue,
            }
        } else {
            comparable(crate::path_identity::lexical_normalize(&entry))
        };
        ceilings.push(ceiling);
    }
    ceilings
}

/// Drop Windows verbatim prefixes so resolved and literal paths compare equal.
fn comparable(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        crate::windows_path::normalize_windows_path(&path)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn classify_failure(
    root: &Path,
    limits: &DiscoveryLimits,
    args: &[&str],
    output: Output,
    verify_unborn: impl FnOnce() -> Result<bool, ProbeError>,
) -> Result<Vec<u8>, ProbeError> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Only Git's ordinary fatal exit (128) can certify absence or an unborn
    // branch. A process killed by a signal may have printed anything first.
    let ordinary_fatal_exit = output.status.code() == Some(128);
    let absence = stderr
        .starts_with("fatal: not a git repository (or any of the parent directories):")
        || stderr.starts_with("fatal: not a git repository (or any parent up to mount point");
    let kind = if ordinary_fatal_exit && absence && !repository_marker_or_uncertainty(root, limits)
    {
        FailureKind::NotRepository
    } else if ordinary_fatal_exit
        && args == ROOT_COMMITS
        && (stderr.starts_with("fatal: ambiguous argument 'HEAD':")
            || stderr.starts_with("fatal: bad revision 'HEAD'"))
        && verify_unborn()?
    {
        FailureKind::NoCommit
    } else {
        FailureKind::Other
    };
    Err(ProbeError::Failed { kind, output })
}

/// Whether any directory Git searched holds a repository marker.
///
/// Git also prints its ordinary absence message when a `.git` it would
/// normally accept is damaged (for example a corrupt HEAD). A marker that
/// looks like a repository, or one that cannot be checked, is therefore
/// uncertainty rather than absence. The scan covers exactly the directories
/// Git searched: it starts at the resolved starting folder and stops below
/// the nearest ceiling directory and, unless discovery may cross filesystems,
/// at the first parent on another device.
fn repository_marker_or_uncertainty(root: &Path, limits: &DiscoveryLimits) -> bool {
    let start = comparable(std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    marker_in_discovery_range(start, limits, false)
}

fn marker_in_discovery_range(start: PathBuf, limits: &DiscoveryLimits, recheck: bool) -> bool {
    // Like Git, only a ceiling that is a proper ancestor of the start counts;
    // the starting folder itself is always searched.
    let ceiling = limits
        .ceilings
        .iter()
        .filter(|ceiling| start != **ceiling && start.starts_with(ceiling))
        .max_by_key(|ceiling| ceiling.components().count());
    let start_device = if limits.one_filesystem {
        match device_of(&start) {
            Ok(device) => device,
            Err(_) => return true,
        }
    } else {
        None
    };
    for directory in start.ancestors() {
        if directory != start {
            if ceiling
                .is_some_and(|ceiling| directory == ceiling || !directory.starts_with(ceiling))
            {
                break;
            }
            if let Some(start_device) = start_device {
                match device_of(directory) {
                    Ok(Some(device)) if device != start_device => break,
                    Ok(_) => {}
                    Err(_) => return true,
                }
            }
        }
        let marker = directory.join(".git");
        if git_marker_is_repository_candidate(&marker) || (recheck && marker.is_symlink()) {
            return true;
        }
        // A bare repository has no `.git` entry; recognise its layout instead.
        // At admission there's no fresh Git diagnostic to back up an unreadable
        // marker, so only a definite missing entry rules out the bare layout.
        if ["HEAD", "objects", "refs"].iter().all(|name| {
            let path = directory.join(name);
            if recheck {
                !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
            } else {
                path.exists()
            }
        }) {
            return true;
        }
    }
    false
}

/// The filesystem device of `path`. Platforms without a device number return
/// `None`, which never stops the scan.
fn device_of(path: &Path) -> io::Result<Option<u64>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(device) = TEST_DEVICE_OF.with(|hook| hook.borrow().as_ref().map(|hook| hook(path)))
    {
        return Ok(device);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map(|metadata| Some(metadata.dev()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Whether a `.git` entry is something Git would treat as a repository.
///
/// Git only accepts a `.git` directory that holds a HEAD file; without one it
/// keeps searching the parent directories. A stub such as a `.git` holding
/// only `info/exclude` is therefore a plain folder, exactly as Git sees it.
/// A `.git` file (a worktree or submodule link) is a candidate because Git
/// follows it. Any entry whose state cannot be read counts as a candidate.
fn git_marker_is_repository_candidate(marker: &Path) -> bool {
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    match std::fs::metadata(marker) {
        Ok(metadata) if metadata.is_dir() => match std::fs::symlink_metadata(marker.join("HEAD")) {
            Ok(_) => true,
            Err(error) => !absent(&error),
        },
        Ok(_) => true,
        Err(error) => !absent(&error),
    }
}

impl Probe<'_> {
    fn unborn_head(&mut self) -> io::Result<bool> {
        // A valid repository without any commit may use the path-derived cache
        // identity. Before allowing that, prove the repository is readable, HEAD
        // names a branch, and that branch's ref really does not exist: a broken
        // or unreadable ref produces the same quiet missing-HEAD result.
        let repository = self.output(["rev-parse", "--git-dir"])?;
        if !repository.status.success() {
            return Ok(false);
        }
        let head = self.output(["rev-parse", "--verify", "--quiet", "HEAD"])?;
        if head.status.code() != Some(1) || !head.stderr.is_empty() {
            return Ok(false);
        }
        let symbolic = self.output(["symbolic-ref", "--quiet", "HEAD"])?;
        if !symbolic.status.success() || !symbolic.stderr.is_empty() {
            return Ok(false);
        }
        let Some(reference) = git_output_path(&symbolic.stdout) else {
            return Ok(false);
        };
        let Some(loose) = self.git_path(reference.as_os_str())? else {
            return Ok(false);
        };
        let Some(packed) = self.git_path(OsStr::new("packed-refs"))? else {
            return Ok(false);
        };
        #[cfg(any(test, feature = "test-support"))]
        BEFORE_LOOSE_REF_CHECK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook(&loose);
            }
        });
        // These filesystem checks run after the Git subprocesses above, so a ref
        // created (or broken) in between is still seen. Only actual nonexistence
        // of the loose ref proves an unborn branch.
        if !matches!(std::fs::symlink_metadata(loose), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            return Ok(false);
        }
        Ok(match std::fs::File::open(packed) {
            Ok(_) => true,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        })
    }

    fn git_path(&mut self, name: &OsStr) -> io::Result<Option<PathBuf>> {
        let output = self.output([OsStr::new("rev-parse"), OsStr::new("--git-path"), name])?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Ok(None);
        }
        Ok(git_output_path(&output.stdout).map(|path| {
            if path.is_absolute() {
                path
            } else {
                self.root.join(path)
            }
        }))
    }
}

/// Test fixture: a real repository whose HEAD file is corrupt, so Git rejects
/// it and prints its ordinary absence message even though a repository exists.
#[cfg(any(test, feature = "test-support"))]
pub fn init_repository_with_corrupt_head_for_test(path: &Path) {
    assert!(command()
        .args(["init", "--quiet"])
        .arg(path)
        .status()
        .unwrap()
        .success());
    std::fs::write(path.join(".git").join("HEAD"), "not a ref\n").unwrap();
}

/// A real repository with every nested-checkout shape below its root:
/// - `linked/`: a linked worktree of this repository (`git worktree add`), to
///   be skipped by project walks;
/// - `vendor/independent/`: a nested independent repository (its own `.git`
///   directory), still walked;
/// - `submod/`: a submodule-style checkout (a `.git` file naming
///   `<root>/.git/modules/submod`), still walked.
#[cfg(any(test, feature = "test-support"))]
pub struct NestedWorktreeFixture {
    pub root: PathBuf,
    pub worktree: PathBuf,
    pub independent: PathBuf,
    pub submodule: PathBuf,
}

/// Test fixture: `root` becomes the repository above, with `marker` written
/// into one committed source file. Asserts Git runs and every step succeeds.
#[cfg(any(test, feature = "test-support"))]
pub fn init_repo_with_nested_worktree_for_test(root: &Path, marker: &str) -> NestedWorktreeFixture {
    assert!(
        crate::developer_tools::git_usable(),
        "nested-worktree fixtures need git"
    );
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let git = |dir: &Path, args: &[&str]| {
        let output = command()
            .args([
                "-c",
                "user.name=AFT Tests",
                "-c",
                "user.email=aft-tests@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_COUNT", "0")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    let source = format!("pub fn probe_marker() {{ let _ = \"{marker}\"; }}\n");
    for relative in ["src/main.rs", "lib/util.rs"] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &source).unwrap();
    }
    git(&root, &["init", "--quiet"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "--quiet", "-m", "initial"]);
    // A linked worktree of this repository, nested in a subfolder of the main
    // checkout: the worktree's `.git` file names its admin dir under the
    // main checkout's `.git/worktrees/`.
    git(&root, &["worktree", "add", "--quiet", "linked"]);
    let worktree = root.join("linked");
    std::fs::write(worktree.join("extra.rs"), &source).unwrap();
    // A nested independent repository: its own `.git` directory.
    let independent = root.join("vendor").join("independent");
    std::fs::create_dir_all(&independent).unwrap();
    git(&independent, &["init", "--quiet"]);
    std::fs::write(independent.join("inner.rs"), &source).unwrap();
    // A submodule-style checkout: a `.git` file whose gitdir lives under
    // `.git/modules/`, not `worktrees/`.
    let submodule = root.join("submod");
    std::fs::create_dir_all(&submodule).unwrap();
    std::fs::create_dir_all(root.join(".git").join("modules").join("submod")).unwrap();
    std::fs::write(submodule.join(".git"), "gitdir: ../.git/modules/submod\n").unwrap();
    std::fs::write(submodule.join("code.rs"), &source).unwrap();
    NestedWorktreeFixture {
        root,
        worktree,
        independent,
        submodule,
    }
}

/// Test fixture: a `.git` folder holding only `info/exclude` and no HEAD, which
/// Git itself does not treat as a repository.
#[cfg(any(test, feature = "test-support"))]
pub fn write_stub_git_directory_for_test(path: &Path) {
    let info = path.join(".git").join("info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("exclude"), "ignored/\n").unwrap();
}

#[cfg(any(test, feature = "test-support"))]
type BeforeLooseRefCheck = Box<dyn FnOnce(&Path)>;
#[cfg(any(test, feature = "test-support"))]
type DeviceOf = Box<dyn Fn(&Path) -> Option<u64>>;
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Test hook run just before the loose-ref existence check in `unborn_head`.
    static BEFORE_LOOSE_REF_CHECK: std::cell::RefCell<Option<BeforeLooseRefCheck>> = const { std::cell::RefCell::new(None) };
    /// Extra child environment applied to every probe command on this thread.
    static TEST_CHILD_ENV: std::cell::RefCell<Vec<(OsString, OsString)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Replacement device lookup for the filesystem-boundary check.
    static TEST_DEVICE_OF: std::cell::RefCell<Option<DeviceOf>> = const { std::cell::RefCell::new(None) };
}

/// Test fixture: an executable `git` stub in `directory` that prints `output`.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn write_stub_git_for_test(directory: &Path, output: &str) {
    std::fs::create_dir_all(directory).unwrap();
    let stub = directory.join("git");
    crate::executable_cache::write_executable(
        &stub,
        format!("#!/bin/sh\nprintf '%s\\n' '{output}'\n").as_bytes(),
    )
    .unwrap();
}

/// A child PATH whose first entry is the relative directory `bin`, followed by
/// the effective PATH, so a `bin/git` stub wins only when the child starts in
/// the folder that holds it.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn relative_bin_path_for_test() -> OsString {
    let mut entries = vec![PathBuf::from("bin")];
    entries.extend(std::env::split_paths(
        crate::effective_path::effective_path(),
    ));
    std::env::join_paths(entries).unwrap()
}

/// Runs `body` with extra child environment for every Git probe started on
/// this thread, leaving AFT's own process environment untouched.
#[cfg(any(test, feature = "test-support"))]
pub fn with_child_env_for_test<R>(overrides: &[(&str, &OsStr)], body: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_CHILD_ENV.with(|env| env.borrow_mut().clear());
        }
    }
    TEST_CHILD_ENV.with(|env| {
        *env.borrow_mut() = overrides
            .iter()
            .map(|(key, value)| (OsString::from(key), value.to_os_string()))
            .collect();
    });
    let _reset = Reset;
    body()
}

/// Decode one line of Git path output, keeping raw bytes on Unix.
fn git_output_path(bytes: &[u8]) -> Option<PathBuf> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn call_keepalive_git_probe_supervises_quiet_child_without_changing_output() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "");
            }
        }
        let release = Release(dir.path().join("release"));
        let clock = Arc::new(AtomicU64::new(0));
        let (tx, pushes) = std::sync::mpsc::channel();
        let origin = Instant::now();
        let token = crate::executor::JobCancellation::new();
        token.set_progress(crate::tool_progress::Progress::with_clock(
            {
                let clock = clock.clone();
                move || origin + Duration::from_millis(clock.load(Ordering::SeqCst))
            },
            move |_| tx.send(()).is_ok(),
        ));
        let root = dir.path().to_owned();
        let work = std::thread::spawn(move || {
            let _token = crate::executor::install_job_cancellation(token);
            supervised_output(Command::new("sh").current_dir(root).args([
                "-c",
                &format!(
                    "{}; printf out; printf err >&2; exit 7",
                    crate::test_gate::gate("release", "sleep 0.02")
                ),
            ]))
        });
        for at in [30_000, 60_000, 90_000, 120_000] {
            clock.store(at, Ordering::SeqCst);
            pushes
                .recv_timeout(Duration::from_secs(30))
                .expect("quiet Git child is supervised");
        }
        drop(release);
        let result = work.join().unwrap().unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout, b"out");
        assert_eq!(result.stderr, b"err");
    }

    use super::*;

    fn failure_kind(result: Result<Vec<u8>, ProbeError>) -> FailureKind {
        match result.unwrap_err() {
            ProbeError::Failed { kind, .. } => kind,
            ProbeError::Spawn(error) => panic!("Git must be runnable for probe fixtures: {error}"),
        }
    }

    #[cfg(unix)]
    fn unlimited() -> DiscoveryLimits {
        DiscoveryLimits {
            ceilings: Vec::new(),
            one_filesystem: false,
        }
    }

    fn init_repository(path: &Path) {
        assert!(command()
            .args(["init", "--quiet"])
            .arg(path)
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn machine_git_command_pins_its_diagnostic_locale() {
        let command = command();
        let env = command
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        for key in ["LC_ALL", "LANG", "LANGUAGE"] {
            assert_eq!(
                env.get(std::ffi::OsStr::new(key)).copied().flatten(),
                Some(std::ffi::OsStr::new("C")),
                "Git diagnostic locale override missing: {key}"
            );
        }
    }

    #[test]
    fn absence_recheck_vetoes_new_bare_and_worktree_markers_or_redirects() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let ceiling = ("GIT_CEILING_DIRECTORIES", dir.path().as_os_str());
        with_child_env_for_test(&[ceiling, ("GIT_DIR", OsStr::new("redirect"))], || {
            assert!(!repository_absence_confirmed(&child));
        });
        with_child_env_for_test(&[ceiling], || {
            assert!(repository_absence_confirmed(&child));
            assert!(!repository_absence_confirmed(&root.join("missing")));
            std::fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::create_dir(root.join("objects")).unwrap();
            std::fs::create_dir(root.join("refs")).unwrap();
            assert!(!repository_absence_confirmed(&child));
        });
        with_child_env_for_test(&[("GIT_CEILING_DIRECTORIES", root.as_os_str())], || {
            assert!(repository_absence_confirmed(&child));
            std::fs::write(child.join(".git"), "gitdir: ../missing\n").unwrap();
            assert!(!repository_absence_confirmed(&child));
        });
    }

    #[test]
    fn corrupt_git_metadata_is_not_repository_absence() {
        let dir = tempfile::tempdir().unwrap();
        crate::git_probe::init_repository_with_corrupt_head_for_test(dir.path());
        assert_eq!(failure_kind(toplevel(dir.path())), FailureKind::Other);
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut 0)),
            FailureKind::Other
        );
    }

    /// Git does not treat a `.git` folder without HEAD as a repository, so such
    /// a stub stays a determinate "not a repository".
    #[test]
    fn stub_git_directory_without_head_is_repository_absence() {
        let dir = tempfile::tempdir().unwrap();
        write_stub_git_directory_for_test(dir.path());
        assert_eq!(
            failure_kind(toplevel(dir.path())),
            FailureKind::NotRepository
        );
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut 0)),
            FailureKind::NotRepository
        );
    }

    #[test]
    fn broken_head_reference_is_not_an_unborn_repository() {
        let dir = tempfile::tempdir().unwrap();
        init_repository(dir.path());
        let head = std::fs::read_to_string(dir.path().join(".git/HEAD")).unwrap();
        let reference = head.trim().strip_prefix("ref: ").unwrap();
        std::fs::write(
            dir.path().join(".git").join(reference),
            "not an object id\n",
        )
        .unwrap();
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut 0)),
            FailureKind::Other
        );
    }

    #[test]
    fn ref_appearing_after_head_verification_is_not_unborn() {
        let dir = tempfile::tempdir().unwrap();
        init_repository(dir.path());
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = reached.clone();
        BEFORE_LOOSE_REF_CHECK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |reference| {
                std::fs::write(reference, "not an object id\n").unwrap();
                observed.set(true);
            }));
        });
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut 0)),
            FailureKind::Other
        );
        assert!(
            reached.get(),
            "real Git missing-HEAD verification must reach the filesystem check"
        );
    }

    #[test]
    fn empty_directory_is_repository_absence_but_unborn_repo_has_no_commit() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            failure_kind(toplevel(dir.path())),
            FailureKind::NotRepository
        );
        init_repository(dir.path());
        assert!(toplevel(dir.path()).is_ok());
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut 0)),
            FailureKind::NoCommit
        );
    }

    #[cfg(unix)]
    #[test]
    fn ambiguous_head_diagnostic_requires_verified_unborn_repository() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let output = Output {
            status: std::process::ExitStatus::from_raw(128 << 8),
            stdout: Vec::new(),
            stderr: b"fatal: ambiguous argument 'HEAD': unknown revision or path not in the working tree.\n".to_vec(),
        };
        assert_eq!(
            failure_kind(classify_failure(
                dir.path(),
                &unlimited(),
                &["rev-list", "--max-parents=0", "HEAD"],
                output,
                || Ok(false),
            )),
            FailureKind::Other
        );
    }

    #[cfg(unix)]
    #[test]
    fn signalled_probe_is_not_absence_even_with_absence_diagnostic() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let output = Output {
            // Raw wait status 9: terminated by SIGKILL, no exit code.
            status: std::process::ExitStatus::from_raw(9),
            stdout: Vec::new(),
            stderr: b"fatal: not a git repository (or any of the parent directories): .git\n"
                .to_vec(),
        };
        assert_eq!(
            failure_kind(classify_failure(
                dir.path(),
                &unlimited(),
                &[],
                output,
                || Ok(false)
            )),
            FailureKind::Other
        );
    }

    fn commit_empty(path: &Path) {
        assert!(command()
            .arg("-C")
            .arg(path)
            .args([
                "-c",
                "user.name=AFT Tests",
                "-c",
                "user.email=aft-tests@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "root",
            ])
            .status()
            .unwrap()
            .success());
    }

    /// Git does not search at or above a ceiling directory, so a repository
    /// there cannot make a plain folder below it uncertain. The ceiling is set
    /// only in the probe's child environment, as Git receives it.
    #[test]
    fn parent_repository_above_a_ceiling_is_not_searched() {
        let parent = tempfile::tempdir().unwrap();
        init_repository(parent.path());
        let child = parent.path().join("work");
        std::fs::create_dir(&child).unwrap();
        let ceiling = parent.path().as_os_str().to_os_string();
        with_child_env_for_test(&[("GIT_CEILING_DIRECTORIES", &ceiling)], || {
            assert_eq!(failure_kind(toplevel(&child)), FailureKind::NotRepository);
            assert_eq!(
                failure_kind(root_commits(&child, &mut 0)),
                FailureKind::NotRepository
            );
        });
    }

    /// Without GIT_DISCOVERY_ACROSS_FILESYSTEM, Git stops at the first parent
    /// on another device, so a repository there cannot make the folder uncertain.
    #[cfg(unix)]
    #[test]
    fn parent_repository_on_another_device_is_not_searched() {
        use std::os::unix::process::ExitStatusExt;
        let parent = tempfile::tempdir().unwrap();
        init_repository(parent.path());
        let child = parent.path().join("mount");
        std::fs::create_dir(&child).unwrap();
        let mounted = std::fs::canonicalize(&child).unwrap();
        TEST_DEVICE_OF.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path: &Path| {
                Some(if path == mounted { 2 } else { 1 })
            }));
        });
        let absence = || Output {
            status: std::process::ExitStatus::from_raw(128 << 8),
            stdout: Vec::new(),
            stderr: b"fatal: not a git repository (or any parent up to mount point /)\n".to_vec(),
        };
        let one_filesystem = DiscoveryLimits {
            ceilings: Vec::new(),
            one_filesystem: true,
        };
        let kind_on_one_filesystem = failure_kind(classify_failure(
            &child,
            &one_filesystem,
            &[],
            absence(),
            || Ok(false),
        ));
        let kind_across = failure_kind(classify_failure(
            &child,
            &unlimited(),
            &[],
            absence(),
            || Ok(false),
        ));
        TEST_DEVICE_OF.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(kind_on_one_filesystem, FailureKind::NotRepository);
        assert_eq!(kind_across, FailureKind::Other);
    }

    /// The filesystem-boundary switch is read from the child environment.
    #[test]
    fn discovery_limits_follow_the_child_environment() {
        for (value, one_filesystem) in [("0", true), ("false", true), ("true", false), ("1", false)]
        {
            let limits = with_child_env_for_test(
                &[("GIT_DISCOVERY_ACROSS_FILESYSTEM", OsStr::new(value))],
                || DiscoveryLimits::from_command(&command()),
            );
            assert_eq!(limits.one_filesystem, one_filesystem, "{value}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_never_answers_is_ended_at_the_limit() {
        let piped = |script: &str| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command.spawn_locked().unwrap()
        };
        let quick = output_within(piped("printf answer; exit 3"), Duration::from_secs(60));
        let quick = quick.unwrap();
        assert_eq!(
            (quick.stdout.as_slice(), quick.status.code()),
            (&b"answer"[..], Some(3))
        );

        let silent = piped("exec sleep 600");
        let pid = silent.id() as libc::pid_t;
        let error = output_within(silent, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // Signal 0 finds the process until it's ended and collected.
        let gone = Instant::now() + Duration::from_secs(30);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(Instant::now() < gone, "the silent child still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Ceiling entries follow Git: relative entries are ignored, entries are
    /// resolved through symlinks, and entries after an empty one are literal.
    #[cfg(unix)]
    #[test]
    fn ceiling_entries_follow_git_parsing_rules() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let link = base.join("link");
        let value = std::env::join_paths([
            PathBuf::from("relative"),
            link.clone(),
            base.join("missing"),
            PathBuf::new(),
            link.clone(),
        ])
        .unwrap();
        assert_eq!(
            ceiling_directories(Some(&value)),
            vec![base.join("real"), link]
        );
    }

    /// The spawn count covers every Git process, including the five that
    /// verify an unborn branch.
    #[test]
    fn root_commit_probe_counts_every_spawned_git_process() {
        let dir = tempfile::tempdir().unwrap();
        init_repository(dir.path());
        let mut unborn = 0;
        assert_eq!(
            failure_kind(root_commits(dir.path(), &mut unborn)),
            FailureKind::NoCommit
        );
        assert_eq!(unborn, 6);
        commit_empty(dir.path());
        let mut committed = 0;
        assert!(root_commits(dir.path(), &mut committed).is_ok());
        assert_eq!(committed, 1);
    }

    #[test]
    fn expired_identity_budget_does_not_start_git() {
        let root = Path::new(".");
        let mut spawned = 7;
        let deadline = Instant::now();
        assert!(root_commits_until(root, &mut spawned, deadline)
            .unwrap_err()
            .is_timeout());
        assert!(head_commit_until(root, &mut spawned, deadline)
            .unwrap_err()
            .is_timeout());
        assert_eq!(
            worktree_dirs_until(root, deadline).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(spawned, 7);
    }

    #[test]
    fn deadline_probes_keep_verified_unborn_and_committed_answers() {
        let dir = tempfile::tempdir().unwrap();
        init_repository(dir.path());
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let mut spawned = 0;
        assert_eq!(
            failure_kind(root_commits_until(dir.path(), &mut spawned, deadline)),
            FailureKind::NoCommit
        );
        assert_eq!(spawned, 6);
        let dirs = worktree_dirs_until(dir.path(), deadline).unwrap();
        assert!(dirs.status.success());
        let dirs = String::from_utf8(dirs.stdout).unwrap();
        let paths: Vec<_> = dirs.lines().map(Path::new).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].is_absolute());
        assert_eq!(paths[0], paths[1]);
        commit_empty(dir.path());
        let root = root_commits_until(dir.path(), &mut spawned, deadline).unwrap();
        assert_eq!(
            head_commit_until(dir.path(), &mut spawned, deadline).unwrap(),
            root
        );
        assert_eq!(spawned, 8);
    }

    #[cfg(unix)]
    #[test]
    fn deadline_probes_do_not_truncate_root_history_or_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let history = "0123456789abcdef0123456789abcdef01234567\n".repeat(2000);
        assert!(history.len() > crate::git_revision::SMALL_OUTPUT_BYTES);
        std::fs::write(root.join("history"), &history).unwrap();
        crate::executable_cache::write_executable(
            &root.join("git"),
            br#"#!/bin/sh
/bin/cat "$2/history"
if [ "$3" = rev-parse ]; then /bin/cat "$2/history" >&2; exit 128; fi
"#,
        )
        .unwrap();
        with_child_env_for_test(&[("PATH", root.as_os_str())], || {
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            assert_eq!(
                root_commits_until(root, &mut 0, deadline).unwrap(),
                history.as_bytes()
            );
            let error = head_commit_until(root, &mut 0, deadline).unwrap_err();
            let ProbeError::Failed {
                kind: FailureKind::Other,
                output,
            } = error
            else {
                panic!("expected the original Git failure: {error:?}");
            };
            assert_eq!(output.stderr, history.as_bytes());
        });
    }
}
