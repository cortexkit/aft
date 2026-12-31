//! External tool runner and auto-formatter detection.
//!
//! Provides subprocess execution with timeout protection, language-to-formatter
//! mapping, and the `auto_format` entry point used by `write_format_validate`.

use crate::process_spawn::CommandExt as _;
use aft_base::network_share::look;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::edit::tool_launcher::{ToolCommand, ToolStdin, ToolTimeout};
use crate::parser::{detect_language, LangId};

mod ignore_rules;
mod stdin_run;
#[cfg(all(test, unix))]
mod stdin_run_tests;

use stdin_run::{install, InstallOutcome, StdinFormatter, StdinResult};
pub use stdin_run::{FormatOutcome, WrittenFile};

/// Result of running an external tool subprocess.
#[derive(Debug)]
pub struct ExternalToolResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub truncated: bool,
}

mod subprocess_outcome {
    use std::process::ExitStatus;

    #[doc(hidden)]
    pub struct SubprocessOutcome {
        #[doc(hidden)]
        pub stdout: String,
        // Formatters keep lossy text; JSON providers use this bit to reject malformed
        // UTF-8 instead of silently replacing bytes before parsing.
        #[doc(hidden)]
        pub stdout_utf8_valid: bool,
        #[doc(hidden)]
        pub stderr: String,
        #[doc(hidden)]
        pub status: ExitStatus,
        #[doc(hidden)]
        pub truncated: bool,
    }
}
#[doc(hidden)]
pub use subprocess_outcome::SubprocessOutcome;

/// Errors from external tool execution.
#[derive(Debug)]
pub enum FormatError {
    /// The tool binary was not found on PATH.
    NotFound { tool: String },
    /// The tool exceeded its timeout and was killed.
    Timeout { tool: String, timeout_secs: u32 },
    /// The tool exited with a non-zero status.
    Failed { tool: String, stderr: String },
    /// No formatter is configured for this language.
    UnsupportedLanguage,
}

/// A configured formatter/checker that cannot be resolved for configure warnings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MissingTool {
    pub kind: String,
    pub language: String,
    pub tool: String,
    pub hint: String,
}

#[derive(Debug, Clone)]
struct ToolCandidate {
    tool: String,
    source: String,
    args: Vec<String>,
    required: bool,
}

#[derive(Debug, Clone)]
enum ToolDetection {
    Found {
        tool: String,
        command: String,
        args: Vec<String>,
    },
    NotConfigured,
    NotInstalled {
        tool: String,
    },
}

/// How a package declares the Rust edition in its Cargo manifest.
enum CargoPackageEdition {
    Explicit(String),
    WorkspaceInherited,
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::NotFound { tool } => write!(f, "formatter not found: {}", tool),
            FormatError::Timeout { tool, timeout_secs } => {
                write!(f, "formatter '{}' timed out after {}s", tool, timeout_secs)
            }
            FormatError::Failed { tool, stderr } => {
                write!(f, "formatter '{}' failed: {}", tool, stderr)
            }
            FormatError::UnsupportedLanguage => write!(f, "unsupported language for formatting"),
        }
    }
}

#[doc(hidden)]
pub use crate::process_group::{isolate_in_process_group, kill_process_tree};

/// Spawn a subprocess and wait for completion with timeout protection.
///
/// Wakes when the tool closes its output pipes, then checks for its exit. On
/// timeout, kills the child process
/// and waits for it to exit. Returns `FormatError::NotFound` when the binary
/// isn't on PATH.
pub fn run_external_tool(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    command: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    timeout_secs: u32,
) -> Result<ExternalToolResult, FormatError> {
    let outcome = tool_policy
        .run(ToolCommand::external(
            command,
            args,
            working_dir,
            timeout_secs,
        ))
        .into_result(command)?;
    let exit_code = outcome.status.code().unwrap_or(-1);
    if exit_code != 0 {
        return Err(FormatError::Failed {
            tool: command.to_string(),
            stderr: outcome.stderr,
        });
    }

    Ok(ExternalToolResult {
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        exit_code,
        truncated: outcome.truncated,
    })
}

const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

// The optional gh numeric-ID lookup and Ruff version check are best-effort probes.
// Their short budget is separate from primary GitHub requests and formatter runs.
#[doc(hidden)]
pub const AVAILABILITY_PROBE_BUDGET: Duration = Duration::from_secs(3);
const PROBE_CAPTURE_BYTES: usize = 4096;

/// Bound the child and pipe lifetime together; callers must reject truncated output.
#[doc(hidden)]
pub fn capture_probe_command(
    command: Command,
    tool: &str,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<SubprocessOutcome, FormatError> {
    capture_bounded_command(
        command,
        tool,
        deadline,
        cancelled,
        PROBE_CAPTURE_BYTES,
        true,
    )
}

#[doc(hidden)]
pub fn capture_bounded_command(
    mut command: Command,
    tool: &str,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
    capture_bytes: usize,
    new_process_group: bool,
) -> Result<SubprocessOutcome, FormatError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if new_process_group {
        isolate_in_process_group(&mut command);
    }
    let child = command
        .spawn_locked()
        .map_err(|error| FormatError::Failed {
            tool: tool.to_string(),
            stderr: error.to_string(),
        })?;
    wait_with_deadline_with_limit(
        child,
        tool,
        deadline,
        cancelled,
        capture_bytes,
        kill_and_wait,
    )
}

/// Share output capture and process-tree cleanup with deadline-bound inspect checks.
#[doc(hidden)]
pub fn wait_with_deadline(
    child: Child,
    command: &str,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> Result<SubprocessOutcome, FormatError> {
    wait_with_deadline_with_limit(
        child,
        command,
        deadline,
        cancelled,
        MAX_CAPTURE_BYTES,
        kill_and_wait,
    )
}

fn kill_and_wait(child: &mut Child) -> Result<(), String> {
    kill_process_tree(child);
    let _ = child.wait();
    Ok(())
}

/// Drain both pipes while the caller handles stopping the supervised process.
#[doc(hidden)]
pub fn wait_with_deadline_with_limit(
    mut child: Child,
    command: &str,
    deadline: Instant,
    cancelled: impl Fn() -> bool,
    capture_bytes: usize,
    stop: impl FnOnce(&mut Child) -> Result<(), String>,
) -> Result<SubprocessOutcome, FormatError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let timeout_secs = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0)) as u32;
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    // Each reader reports when its pipe reaches end of file. A tool closes
    // both pipes when it exits, so waiting on these reports wakes the loop
    // below as soon as the tool is done, instead of a fixed 50 ms sleep that
    // added up to 50 ms to every format and tool run.
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    let stdout_closed = closed_tx.clone();
    let stdout_thread = thread::spawn(move || {
        let output = read_bounded_bytes(stdout_pipe, capture_bytes);
        let _ = stdout_closed.send(());
        output
    });
    let stderr_thread = thread::spawn(move || {
        let output = read_bounded_to_string(stderr_pipe, capture_bytes);
        let _ = closed_tx.send(());
        output
    });
    let mut open_pipes = 2u8;
    // Once both pipes are closed the tool is exiting; its exit status can lag
    // the close by a moment, so poll with a short, growing interval.
    let mut exit_poll = Duration::from_millis(1);

    loop {
        match child.try_wait() {
            Ok(Some(status)) if open_pipes == 0 => {
                let (stdout, stdout_truncated) = stdout_thread.join().unwrap_or_default();
                let (stderr, stderr_truncated) = stderr_thread.join().unwrap_or_default();
                return Ok(SubprocessOutcome {
                    stdout_utf8_valid: std::str::from_utf8(&stdout).is_ok(),
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr,
                    status,
                    truncated: stdout_truncated || stderr_truncated,
                });
            }
            Ok(status) => {
                if status.is_none() {
                    // tool-provider CONTRACT.md §4.4: observing a live child
                    // is supervision work, even for a silent formatter/checker.
                    crate::tool_progress::report();
                }
                let now = Instant::now();
                if now >= deadline || cancelled() {
                    stop(&mut child).map_err(|stderr| FormatError::Failed {
                        tool: command.to_string(),
                        stderr,
                    })?;
                    // Do NOT block joining the reader threads — orphaned
                    // grandchildren may still hold the pipes open even after
                    // the immediate child is gone. The threads will detach
                    // and clean up when pipes finally close.
                    return Err(FormatError::Timeout {
                        tool: command.to_string(),
                        timeout_secs,
                    });
                }
                let remaining = deadline - now;
                if open_pipes > 0 {
                    // Child exit does not prove EOF: a descendant may still own
                    // a pipe. Keep deadline/cancellation active until both close.
                    match closed_rx.recv_timeout(remaining.min(EXIT_POLL_MAX)) {
                        Ok(()) => open_pipes -= 1,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => open_pipes = 0,
                    }
                } else {
                    let pause = exit_poll.min(remaining);
                    #[cfg(test)]
                    {
                        if pause >= EXIT_POLL_MAX {
                            FULL_POLL_SLEEPS.with(|count| count.set(count.get() + 1));
                        }
                    }
                    thread::sleep(pause);
                    exit_poll = (exit_poll * 2).min(EXIT_POLL_MAX);
                }
            }
            Err(e) => {
                stop(&mut child).map_err(|stderr| FormatError::Failed {
                    tool: command.to_string(),
                    stderr,
                })?;
                // Same rationale as the timeout branch: don't block on join.
                return Err(FormatError::Failed {
                    tool: command.to_string(),
                    stderr: format!("try_wait error: {}", e),
                });
            }
        }
    }
}

/// Longest pause between exit checks once a tool has closed its pipes; a
/// tool that closes them and keeps running is checked this often.
const EXIT_POLL_MAX: Duration = Duration::from_millis(50);

#[cfg(test)]
thread_local! {
    /// Exit-check pauses of the full poll interval on this thread.
    static FULL_POLL_SLEEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_bounded_to_string<R: Read>(reader: R, limit: usize) -> (String, bool) {
    let (bytes, truncated) = read_bounded_bytes(reader, limit);
    (String::from_utf8_lossy(&bytes).into_owned(), truncated)
}

fn read_bounded_bytes<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let mut scratch = [0u8; 8192];
    let mut truncated = false;

    loop {
        let read = match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };

        let remaining = limit.saturating_sub(bytes.len());
        if remaining > 0 {
            let keep = remaining.min(read);
            bytes.extend_from_slice(&scratch[..keep]);
            if keep < read {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }

    (bytes, truncated)
}

/// TTL for tool availability and resolution cache entries.
const TOOL_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuffAvailability {
    Available,
    Unavailable,
    Unknown,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ToolCacheKey {
    command: String,
    project_root: PathBuf,
}

static TOOL_RESOLUTION_CACHE: std::sync::LazyLock<
    Mutex<HashMap<ToolCacheKey, (Option<PathBuf>, Instant)>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static TOOL_AVAILABILITY_CACHE: std::sync::LazyLock<
    Mutex<HashMap<String, (RuffAvailability, Instant)>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn tool_cache_key(command: &str, project_root: Option<&Path>) -> ToolCacheKey {
    ToolCacheKey {
        command: command.to_string(),
        project_root: project_root.map(Path::to_path_buf).unwrap_or_default(),
    }
}

fn availability_cache_key(command: &str, project_root: Option<&Path>) -> String {
    let root = project_root
        .map(|path| path.to_string_lossy())
        .unwrap_or_default();
    format!("{}\0{}", command, root)
}

pub fn clear_tool_cache() {
    if let Ok(mut cache) = TOOL_RESOLUTION_CACHE.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = TOOL_AVAILABILITY_CACHE.lock() {
        cache.clear();
    }
}

/// Forget every answer, above all "not found", once the search path changed.
fn forget_tools_of_old_path() {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let path = crate::effective_path::generation();
    if SEEN.swap(path, Ordering::AcqRel) != path {
        clear_tool_cache();
    }
}

/// Invalidate only the tool-cache entries scoped to `project_root`.
///
/// The resolution and availability caches are both keyed by project root, and a
/// tool's resolved location depends only on the root in its key (node_modules/.bin
/// is relative to that root; PATH and well-known lookups are root-independent), so
/// reconfiguring one root can never stale another root's entry. A global clear on
/// every root change was therefore both unnecessary and harmful: under the daemon
/// it dumped every other root's cache, and because it ran on a configure background
/// thread it raced test-local cache assertions elsewhere in the process. Scoping the
/// clear to the reconfigured root removes both problems.
pub fn clear_tool_cache_for_root(project_root: Option<&Path>) {
    let scoped_root = project_root.map(Path::to_path_buf).unwrap_or_default();
    if let Ok(mut cache) = TOOL_RESOLUTION_CACHE.lock() {
        cache.retain(|key, _| key.project_root != scoped_root);
    }
    let root_suffix = format!(
        "\0{}",
        project_root
            .map(|path| path.to_string_lossy())
            .unwrap_or_default()
    );
    if let Ok(mut cache) = TOOL_AVAILABILITY_CACHE.lock() {
        cache.retain(|key, _| !key.ends_with(&root_suffix));
    }
}

/// Resolve a tool by checking node_modules/.bin relative to project_root, then PATH.
/// Returns the full path to the tool if found, otherwise None.
fn resolve_tool(command: &str, project_root: Option<&Path>) -> Option<String> {
    forget_tools_of_old_path();
    let key = tool_cache_key(command, project_root);
    if let Ok(cache) = TOOL_RESOLUTION_CACHE.lock() {
        if let Some((resolved, checked_at)) = cache.get(&key) {
            if checked_at.elapsed() < TOOL_CACHE_TTL {
                return resolved
                    .as_ref()
                    .map(|path| path.to_string_lossy().to_string());
            }
        }
    }

    let resolved = resolve_tool_uncached(command, project_root);
    if let Ok(mut cache) = TOOL_RESOLUTION_CACHE.lock() {
        cache.insert(key, (resolved.clone(), Instant::now()));
    }
    resolved.map(|path| path.to_string_lossy().to_string())
}

pub(crate) fn resolve_tool_uncached(command: &str, project_root: Option<&Path>) -> Option<PathBuf> {
    // 1. Check node_modules/.bin/<command> relative to project root. On
    // Windows, package managers usually create .cmd/.bat/.ps1 shims rather
    // than extensionless executables, so probe PATHEXT-style variants too.
    if let Some(root) = project_root {
        let local_bin_dir = root.join("node_modules").join(".bin");
        for local_bin in local_node_bin_candidates(&local_bin_dir, command) {
            if look::exists(&local_bin) {
                return Some(local_bin);
            }
        }
    }

    // 2. PATH via `which` + manual walk (mirrors magic-context findOnPath).
    if let Some(path) = crate::tool_path::resolve_on_path(command) {
        return Some(path);
    }

    // 3. Fall back to well-known install locations the editor's PATH may
    // not contain. GitHub issue #47: macOS GUI launches (Spotlight, Dock,
    // Alfred) and some Linux desktop launchers drop /opt/homebrew/bin and
    // similar from PATH, making PATH lookups fail even though the user
    // genuinely has the tool installed. Returning the absolute path here
    // means downstream `Command::new(resolved)` works regardless.
    try_well_known_path_lookup(command)
}

fn local_node_bin_candidates(bin_dir: &Path, command: &str) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let command_path = Path::new(command);
        if command_path.extension().is_some() {
            return vec![bin_dir.join(command)];
        }

        let mut candidates = vec![bin_dir.join(command)];
        candidates.extend(
            windows_local_node_bin_extensions(std::env::var_os("PATHEXT").as_deref())
                .into_iter()
                .map(|ext| bin_dir.join(format!("{command}{ext}"))),
        );
        candidates
    }

    #[cfg(not(windows))]
    {
        vec![bin_dir.join(command)]
    }
}

#[cfg(any(windows, test))]
fn windows_local_node_bin_extensions(pathext: Option<&std::ffi::OsStr>) -> Vec<String> {
    const DEFAULT_ORDER: [&str; 4] = [".cmd", ".exe", ".bat", ".ps1"];
    let allowed: HashSet<&str> = DEFAULT_ORDER.into_iter().collect();

    let mut ordered = Vec::new();
    if let Some(pathext) = pathext.and_then(|value| value.to_str()) {
        for ext in pathext.split(';') {
            let normalized = ext.trim().to_ascii_lowercase();
            if allowed.contains(normalized.as_str()) && !ordered.contains(&normalized) {
                ordered.push(normalized);
            }
        }
    }

    for ext in DEFAULT_ORDER {
        if !ordered.iter().any(|existing| existing == ext) {
            ordered.push(ext.to_string());
        }
    }

    ordered
}

/// Look up `command` in the well-known install locations that GUI-launched
/// editors commonly miss from PATH. Returns the absolute path so the caller
/// invokes the tool via `Command::new(absolute_path)` regardless of PATH.
///
/// Search order is built by `well_known_search_paths`:
/// 1. `/opt/homebrew/bin` (Apple Silicon Homebrew)
/// 2. `/usr/local/bin` (Intel Mac Homebrew + most manual Linux installs)
/// 3. `/usr/local/go/bin` (official go.dev installer)
/// 4. `/usr/bin` (distro-packaged tools)
/// 5. `/snap/bin` (snap-packaged tools)
/// 6. `$HOME/.cargo/bin` (cargo install — rustfmt, etc.)
/// 7. `$HOME/go/bin` (`go install` default GOPATH layout)
/// 8. `$HOME/.local/bin` (pip --user, pipx, npm prefix, many shell scripts)
///
/// Each candidate is verified to (a) exist as a regular file and (b) be
/// executable; we don't spawn `--version` here because spawning an
/// absolute-path candidate that doesn't accept `--version` would emit a
/// false negative (and Rust's `fs::metadata` is much cheaper than a spawn).
fn try_well_known_path_lookup(command: &str) -> Option<PathBuf> {
    // Test-only escape hatch: integration tests that need to assert
    // "tool not installed" semantics set AFT_DISABLE_WELL_KNOWN_LOOKUP=1
    // so CI runners with a system tsc/biome/etc. at /usr/local/bin don't
    // silently make those tests pass. Production callers never set this.
    if std::env::var_os("AFT_DISABLE_WELL_KNOWN_LOOKUP").is_some() {
        return None;
    }
    if cfg!(windows) {
        let user_profile = crate::environment::non_empty_os_var("USERPROFILE");
        for dir in crate::tool_path::well_known_windows_bin_dirs(user_profile.as_deref()) {
            if let Some(found) = crate::tool_path::probe_tool_in_dir(&dir, command) {
                return Some(found);
            }
        }
        return None;
    }
    let home = crate::environment::non_empty_os_var("HOME");
    let candidates = well_known_search_paths(command, home.as_deref());
    try_well_known_path_lookup_in(&candidates)
}

/// Build the candidate path list for the given command name and HOME value.
/// Extracted so tests can drive the lookup with a controlled HOME without
/// mutating process-global env vars.
fn well_known_search_paths(command: &str, home: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(8);
    candidates.push(PathBuf::from("/opt/homebrew/bin").join(command));
    candidates.push(PathBuf::from("/usr/local/bin").join(command));
    // System/distro install locations a GUI-launched editor's truncated PATH
    // often misses. /usr/local/go/bin is where the official go.dev installer
    // puts the Go toolchain (gofmt, go); /snap/bin and /usr/bin cover
    // distro-packaged installs (Go from apt/snap, etc.).
    candidates.push(PathBuf::from("/usr/local/go/bin").join(command));
    candidates.push(PathBuf::from("/usr/bin").join(command));
    candidates.push(PathBuf::from("/snap/bin").join(command));
    if let Some(home) = home {
        let home_path = PathBuf::from(home);
        candidates.push(home_path.join(".cargo/bin").join(command));
        candidates.push(home_path.join("go/bin").join(command));
        candidates.push(home_path.join(".local/bin").join(command));
    }
    candidates
}

/// Build the candidate path list for the given command name using well-known
/// Windows install locations. Extracted so tests can drive the lookup with a
/// controlled USERPROFILE without mutating process-global env vars.
///
/// Search order:
/// 1. `C:\Go\bin\<command>.exe` — Windows Go installer (default path)
/// 2. `C:\Program Files\Go\bin\<command>.exe` — Windows Go installer (Program Files)
/// 3. `%USERPROFILE%\.cargo\bin\<command>.exe` — `cargo install`
/// 4. `%USERPROFILE%\go\bin\<command>.exe` — `go install` with default GOPATH
///
/// Walk a pre-built candidate list, returning the first file that exists and
/// is executable. Extracted from `try_well_known_path_lookup` so tests can
/// inject candidates anchored at a tempdir.
fn try_well_known_path_lookup_in(candidates: &[PathBuf]) -> Option<PathBuf> {
    for candidate in candidates {
        if let Ok(metadata) = look::metadata(candidate) {
            if metadata.is_file() && is_executable(&metadata) {
                return Some(candidate.clone());
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    // Windows: the well-known Windows paths in `try_well_known_path_lookup`
    // construct .exe paths which are always executable (or the metadata check
    // already filters out non-files). This stub exists for compile-time
    // completeness on the POSIX candidate path used during non-Windows builds.
    true
}

/// Whether a tool referenced by configure missing-tool warnings is resolvable.
///
/// This check must remain existence-only. A project-local tool is repository-
/// controlled code, so configure and warm paths must never execute it—even for
/// a seemingly harmless `--version` probe. Version checks belong in the actual
/// format operation below, after the user or agent has initiated formatting.
#[doc(hidden)]
pub fn tool_available_for_missing_warning(tool: &str, project_root: Option<&Path>) -> bool {
    resolve_tool_uncached(tool, project_root).is_some()
}

#[cfg(all(unix, feature = "test-support"))]
#[doc(hidden)]
pub fn ruff_probe_refused_for_test(
    policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    project_root: Option<&Path>,
) -> bool {
    ruff_format_available(policy, project_root) == RuffAvailability::Refused
}

fn ruff_format_available(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    project_root: Option<&Path>,
) -> RuffAvailability {
    // A shared version result cannot authorize this request's launch. Check
    // under its policy first, even when another session warmed the cache.
    let mut command = match ruff_version_command(tool_policy, project_root) {
        Ok(command) => command,
        Err(status) => return status,
    };
    ruff_format_availability_with_probe(project_root, || {
        command.timeout = ToolTimeout::Deadline(Instant::now() + AVAILABILITY_PROBE_BUDGET);
        ruff_version_outcome_available(tool_policy.run(command).into_result("ruff"))
    })
}

fn ruff_format_availability_with_probe(
    project_root: Option<&Path>,
    probe: impl FnOnce() -> RuffAvailability,
) -> RuffAvailability {
    forget_tools_of_old_path();
    let key = availability_cache_key("ruff-format", project_root);
    if let Ok(cache) = TOOL_AVAILABILITY_CACHE.lock() {
        if let Some((availability, checked_at)) = cache.get(&key) {
            if checked_at.elapsed() < TOOL_CACHE_TTL {
                return *availability;
            }
        }
    }

    let result = probe();
    if matches!(
        result,
        RuffAvailability::Available | RuffAvailability::Unavailable
    ) {
        if let Ok(mut cache) = TOOL_AVAILABILITY_CACHE.lock() {
            cache.insert(key, (result, Instant::now()));
        }
    }
    result
}

fn ruff_version_command(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    project_root: Option<&Path>,
) -> Result<ToolCommand, RuffAvailability> {
    let command = resolve_tool("ruff", project_root).ok_or(RuffAvailability::Unavailable)?;
    let mut command = ToolCommand::external(&command, &["--version"], None, 0);
    command.tool = "ruff".into();
    command.stdin = ToolStdin::Null;
    tool_policy.check(&command).map_err(|error| {
        let error = FormatError::Failed {
            tool: command.program.to_string_lossy().into_owned(),
            stderr: error.0,
        };
        crate::slog_warn!("ruff version launch refused by request policy: {error}");
        RuffAvailability::Refused
    })?;
    Ok(command)
}

#[cfg(all(test, unix))]
fn ruff_version_command_available(version_command: Command, deadline: Instant) -> RuffAvailability {
    ruff_version_outcome_available(capture_probe_command(
        version_command,
        "ruff",
        deadline,
        || crate::executor::current_job_cancelled(),
    ))
}

fn ruff_version_outcome_available(
    outcome: Result<SubprocessOutcome, FormatError>,
) -> RuffAvailability {
    let output = match outcome {
        Ok(output) if output.truncated => return RuffAvailability::Unknown,
        Ok(output) => output,
        Err(FormatError::Timeout { .. }) => return RuffAvailability::Unknown,
        Err(_) => return RuffAvailability::Unavailable,
    };

    let version_str = output.stdout;
    // Parse "ruff X.Y.Z" or just "X.Y.Z".
    let version_part = version_str
        .trim()
        .strip_prefix("ruff ")
        .unwrap_or(version_str.trim());

    let parts: Vec<&str> = version_part.split('.').collect();
    let (major, minor, patch) = match (
        parts.first().and_then(|part| part.parse::<u32>().ok()),
        parts.get(1).and_then(|part| part.parse::<u32>().ok()),
        parts.get(2).and_then(|part| part.parse::<u32>().ok()),
    ) {
        (Some(major), Some(minor), Some(patch)) => (major, minor, patch),
        _ => {
            crate::slog_warn!(
                "ruff formatter version check could not parse {:?}; require >= 0.1.2",
                version_part
            );
            return RuffAvailability::Unavailable;
        }
    };

    // Require >= 0.1.2 where ruff format became stable.
    if (major, minor, patch) < (0, 1, 2) {
        crate::slog_warn!(
            "ruff formatter version {} is too old for `ruff format`; require >= 0.1.2",
            version_part
        );
        RuffAvailability::Unavailable
    } else {
        RuffAvailability::Available
    }
}

fn resolve_candidate_tool(
    candidate: &ToolCandidate,
    project_root: Option<&Path>,
) -> Option<String> {
    resolve_tool(&candidate.tool, project_root)
}

fn lang_key(lang: LangId) -> &'static str {
    match lang {
        LangId::TypeScript | LangId::JavaScript | LangId::Tsx => "typescript",
        LangId::Python => "python",
        LangId::Rust => "rust",
        LangId::Go => "go",
        LangId::C => "c",
        LangId::Cpp => "cpp",
        LangId::Cuda => "cuda",
        LangId::Metal => "metal",
        LangId::Zig => "zig",
        LangId::CSharp => "csharp",
        LangId::Bash => "bash",
        LangId::Solidity => "solidity",
        LangId::Scss => "scss",
        LangId::Vue => "vue",
        LangId::Json => "json",
        LangId::Scala => "scala",
        LangId::Java => "java",
        LangId::Ruby => "ruby",
        LangId::Kotlin => "kotlin",
        LangId::Swift => "swift",
        LangId::Php => "php",
        LangId::Lua => "lua",
        LangId::Luau => "luau",
        LangId::SystemVerilog => "systemverilog",
        LangId::Hlsl => "hlsl",
        LangId::Perl => "perl",
        LangId::Html => "html",
        LangId::Markdown => "markdown",
        LangId::Yaml => "yaml",
        LangId::Pascal => "pascal",
        LangId::R => "r",
        LangId::Groovy => "groovy",
        LangId::ObjC => "objc",
        LangId::Toml => "toml",
        LangId::Nix => "nix",
    }
}

fn has_formatter_support(lang: LangId) -> bool {
    matches!(
        lang,
        LangId::TypeScript
            | LangId::JavaScript
            | LangId::Tsx
            | LangId::Python
            | LangId::Rust
            | LangId::Go
            | LangId::Nix
    )
}

fn has_checker_support(lang: LangId) -> bool {
    matches!(
        lang,
        LangId::TypeScript
            | LangId::JavaScript
            | LangId::Tsx
            | LangId::Python
            | LangId::Rust
            | LangId::Go
    )
}

fn nearest_package_manifest<'a>(directories: impl Iterator<Item = &'a Path>) -> Option<PathBuf> {
    for directory in directories {
        let manifest = directory.join("Cargo.toml");
        if let Ok(source) = look::read_to_string(&manifest) {
            if let Ok(value) = toml::from_str::<toml::Value>(&source) {
                if value.get("package").is_some() {
                    return Some(manifest);
                }
            }
        }
    }
    None
}

fn cargo_package_edition(manifest: &Path) -> Option<CargoPackageEdition> {
    let source = look::read_to_string(manifest).ok()?;
    let value: toml::Value = toml::from_str(&source).ok()?;
    let edition = value.get("package")?.get("edition")?;

    if let Some(edition) = edition.as_str() {
        return Some(CargoPackageEdition::Explicit(edition.to_string()));
    }

    edition
        .get("workspace")
        .and_then(toml::Value::as_bool)
        .filter(|workspace| *workspace)
        .map(|_| CargoPackageEdition::WorkspaceInherited)
}

fn workspace_package_edition<'a>(directories: impl Iterator<Item = &'a Path>) -> Option<String> {
    for directory in directories {
        let workspace_manifest = directory.join("Cargo.toml");
        if let Ok(source) = look::read_to_string(&workspace_manifest) {
            if let Ok(value) = toml::from_str::<toml::Value>(&source) {
                if let Some(workspace) = value.get("workspace") {
                    return workspace
                        .get("package")
                        .and_then(|package| package.get("edition"))
                        .and_then(toml::Value::as_str)
                        .map(str::to_string);
                }
            }
        }
    }
    None
}

/// Build rustfmt arguments from the nearest package manifest for the file.
///
/// Manifests are read for each format request rather than cached: rustfmt's
/// process startup dominates one or two small local reads, and this makes
/// Cargo.toml edits take effect immediately.
fn rustfmt_args<'a>(directories: impl Iterator<Item = &'a Path> + Clone) -> Vec<String> {
    let manifest = nearest_package_manifest(directories.clone());
    match manifest.as_deref().and_then(cargo_package_edition) {
        Some(CargoPackageEdition::Explicit(edition)) => vec!["--edition".to_string(), edition],
        Some(CargoPackageEdition::WorkspaceInherited) => manifest
            .as_deref()
            .and_then(|manifest| {
                workspace_package_edition(
                    directories.skip_while(|directory| Some(*directory) != manifest.parent()),
                )
            })
            .map(|edition| vec!["--edition".to_string(), edition])
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Arguments that make `tool` read the text on stdin and print the result on
/// stdout, so that it never opens the real file for writing.
///
/// `file` tells the tool which language, configuration and ignore rules apply.
/// rustfmt, gofmt and nixfmt take no file name: they read stdin when no file
/// is given, and rustfmt finds its configuration from the working directory.
fn stdin_formatter_args(tool: &str, file: &Path) -> Vec<String> {
    let name = file.to_string_lossy().into_owned();
    match tool {
        "biome" => vec!["format".into(), format!("--stdin-file-path={name}")],
        "oxfmt" | "prettier" => vec!["--stdin-filepath".into(), name],
        "deno" => {
            let extension = file.extension().unwrap_or_default().to_string_lossy();
            vec!["fmt".into(), "--ext".into(), extension.into(), "-".into()]
        }
        "ruff" => vec!["format".into(), "--stdin-filename".into(), name, "-".into()],
        "black" => vec!["--stdin-filename".into(), name, "-".into()],
        "goimports" => vec!["-srcdir".into(), name],
        _ => Vec::new(),
    }
}

enum FormatterConfigSearch<'a> {
    Project(Option<&'a Path>),
    OutsideAncestors,
}

fn outside_formatter_config_dirs<'a>(file: &'a Path, home: Option<&Path>) -> Vec<&'a Path> {
    const MAX_ANCESTOR_DIRS: usize = 64;
    let mut dirs = Vec::new();
    let mut next = file.parent();
    for _ in 0..MAX_ANCESTOR_DIRS {
        let Some(dir) = next.filter(|dir| Some(*dir) != home) else {
            break;
        };
        dirs.push(dir);
        // Include the repository root, including a linked worktree's .git file.
        // If a marker can't be checked, don't assume it's safe to search higher.
        match std::fs::symlink_metadata(dir.join(".git")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => next = dir.parent(),
            _ => break,
        }
    }
    dirs
}

fn formatter_candidates(
    lang: LangId,
    overrides: &HashMap<String, String>,
    search: FormatterConfigSearch<'_>,
    path: &Path,
) -> Vec<ToolCandidate> {
    if let Some(preferred) = overrides.get(lang_key(lang)) {
        return explicit_formatter_candidate(preferred, path, lang);
    }

    match search {
        FormatterConfigSearch::Project(root) => {
            detected_formatter_candidates(lang, root, path, || {
                rustfmt_args(path.parent().into_iter().flat_map(Path::ancestors))
            })
        }
        FormatterConfigSearch::OutsideAncestors => {
            let home = std::env::home_dir().map(|home| {
                crate::path_identity::normalize_path(
                    &crate::system_temp::resolve_with_existing_ancestors(&home),
                )
            });
            let directories = outside_formatter_config_dirs(path, home.as_deref());
            for dir in &directories {
                let candidates = detected_formatter_candidates(lang, Some(dir), path, || {
                    rustfmt_args(directories.iter().copied())
                });
                if !candidates.is_empty() {
                    return candidates;
                }
            }
            Vec::new()
        }
    }
}

fn detected_formatter_candidates(
    lang: LangId,
    config_dir: Option<&Path>,
    path: &Path,
    rust_args: impl FnOnce() -> Vec<String>,
) -> Vec<ToolCandidate> {
    match lang {
        LangId::TypeScript | LangId::JavaScript | LangId::Tsx => {
            if has_project_config(config_dir, &["biome.json", "biome.jsonc"]) {
                vec![ToolCandidate {
                    tool: "biome".to_string(),
                    source: "biome.json".to_string(),
                    args: stdin_formatter_args("biome", path),
                    required: true,
                }]
            } else if has_project_config(
                config_dir,
                &[".oxfmtrc.json", ".oxfmtrc.jsonc", "oxfmt.config.ts"],
            ) {
                vec![ToolCandidate {
                    tool: "oxfmt".to_string(),
                    source: "oxfmt config".to_string(),
                    args: stdin_formatter_args("oxfmt", path),
                    required: true,
                }]
            } else if has_project_config(
                config_dir,
                &[
                    ".prettierrc",
                    ".prettierrc.json",
                    ".prettierrc.yml",
                    ".prettierrc.yaml",
                    ".prettierrc.js",
                    ".prettierrc.cjs",
                    ".prettierrc.mjs",
                    ".prettierrc.toml",
                    "prettier.config.js",
                    "prettier.config.cjs",
                    "prettier.config.mjs",
                ],
            ) {
                vec![ToolCandidate {
                    tool: "prettier".to_string(),
                    source: "Prettier config".to_string(),
                    args: stdin_formatter_args("prettier", path),
                    required: true,
                }]
            } else if has_project_config(config_dir, &["deno.json", "deno.jsonc"]) {
                vec![ToolCandidate {
                    tool: "deno".to_string(),
                    source: "deno.json".to_string(),
                    args: stdin_formatter_args("deno", path),
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Python => {
            if has_project_config(config_dir, &["ruff.toml", ".ruff.toml"])
                || has_pyproject_tool(config_dir, "ruff")
            {
                vec![ToolCandidate {
                    tool: "ruff".to_string(),
                    source: "ruff config".to_string(),
                    args: stdin_formatter_args("ruff", path),
                    required: true,
                }]
            } else if has_pyproject_tool(config_dir, "black") {
                vec![ToolCandidate {
                    tool: "black".to_string(),
                    source: "pyproject.toml".to_string(),
                    args: stdin_formatter_args("black", path),
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Rust => {
            if has_project_config(config_dir, &["Cargo.toml"]) {
                vec![ToolCandidate {
                    tool: "rustfmt".to_string(),
                    source: "Cargo.toml".to_string(),
                    args: rust_args(),
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Go => {
            if has_project_config(config_dir, &["go.mod"]) {
                vec![
                    ToolCandidate {
                        tool: "goimports".to_string(),
                        source: "go.mod".to_string(),
                        args: stdin_formatter_args("goimports", path),
                        required: false,
                    },
                    ToolCandidate {
                        tool: "gofmt".to_string(),
                        source: "go.mod".to_string(),
                        args: stdin_formatter_args("gofmt", path),
                        required: true,
                    },
                ]
            } else {
                Vec::new()
            }
        }
        LangId::C
        | LangId::Cpp
        | LangId::Cuda
        | LangId::Metal
        | LangId::Zig
        | LangId::CSharp
        | LangId::Bash
        | LangId::Solidity
        | LangId::Scss
        | LangId::Vue
        | LangId::Json
        | LangId::Scala
        | LangId::Java
        | LangId::Ruby
        | LangId::Kotlin
        | LangId::Swift
        | LangId::Php
        | LangId::Lua
        | LangId::Perl
        | LangId::Pascal
        | LangId::R
        | LangId::Groovy
        | LangId::ObjC
        | LangId::Toml
        | LangId::Luau
        | LangId::Hlsl
        | LangId::Nix
        | LangId::SystemVerilog => Vec::new(),
        LangId::Html => Vec::new(),
        LangId::Markdown => Vec::new(),
        LangId::Yaml => Vec::new(),
    }
}

fn checker_candidates(lang: LangId, config: &Config, file_str: &str) -> Vec<ToolCandidate> {
    let project_root = config.project_root.as_deref();
    if let Some(preferred) = config.checker.get(lang_key(lang)) {
        return explicit_checker_candidate(preferred, file_str);
    }

    match lang {
        LangId::TypeScript | LangId::JavaScript | LangId::Tsx => {
            if has_project_config(project_root, &["biome.json", "biome.jsonc"]) {
                vec![ToolCandidate {
                    tool: "biome".to_string(),
                    source: "biome.json".to_string(),
                    args: vec![
                        "check".to_string(),
                        "--reporter=json".to_string(),
                        file_str.to_string(),
                    ],
                    required: true,
                }]
            } else if has_project_config(project_root, &["tsconfig.json"]) {
                vec![ToolCandidate {
                    tool: "tsc".to_string(),
                    source: "tsconfig.json".to_string(),
                    args: vec![
                        "--noEmit".to_string(),
                        "--pretty".to_string(),
                        "false".to_string(),
                    ],
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Python => {
            if has_project_config(project_root, &["pyrightconfig.json"])
                || has_pyproject_tool(project_root, "pyright")
            {
                vec![ToolCandidate {
                    tool: "pyright".to_string(),
                    source: "pyright config".to_string(),
                    args: vec!["--outputjson".to_string(), file_str.to_string()],
                    required: true,
                }]
            } else if has_project_config(project_root, &["ruff.toml", ".ruff.toml"])
                || has_pyproject_tool(project_root, "ruff")
            {
                vec![ToolCandidate {
                    tool: "ruff".to_string(),
                    source: "ruff config".to_string(),
                    args: vec![
                        "check".to_string(),
                        "--output-format=json".to_string(),
                        file_str.to_string(),
                    ],
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Rust => {
            if has_project_config(project_root, &["Cargo.toml"]) {
                vec![ToolCandidate {
                    tool: "cargo".to_string(),
                    source: "Cargo.toml".to_string(),
                    args: vec!["check".to_string(), "--message-format=json".to_string()],
                    required: true,
                }]
            } else {
                Vec::new()
            }
        }
        LangId::Go => {
            if has_project_config(project_root, &["go.mod"]) {
                vec![
                    ToolCandidate {
                        tool: "staticcheck".to_string(),
                        source: "go.mod".to_string(),
                        args: vec!["-f".to_string(), "json".to_string(), file_str.to_string()],
                        required: false,
                    },
                    ToolCandidate {
                        tool: "go".to_string(),
                        source: "go.mod".to_string(),
                        args: vec!["vet".to_string(), file_str.to_string()],
                        required: true,
                    },
                ]
            } else {
                Vec::new()
            }
        }
        LangId::C
        | LangId::Cpp
        | LangId::Cuda
        | LangId::Metal
        | LangId::Zig
        | LangId::CSharp
        | LangId::Bash
        | LangId::Solidity
        | LangId::Scss
        | LangId::Vue
        | LangId::Json
        | LangId::Scala
        | LangId::Java
        | LangId::Ruby
        | LangId::Kotlin
        | LangId::Swift
        | LangId::Php
        | LangId::Lua
        | LangId::Perl
        | LangId::Pascal
        | LangId::R
        | LangId::Groovy
        | LangId::ObjC
        | LangId::Toml
        | LangId::Luau
        | LangId::Hlsl
        | LangId::Nix
        | LangId::SystemVerilog => Vec::new(),
        LangId::Html => Vec::new(),
        LangId::Markdown => Vec::new(),
        LangId::Yaml => Vec::new(),
    }
}

fn explicit_formatter_candidate(name: &str, path: &Path, lang: LangId) -> Vec<ToolCandidate> {
    let known = match name {
        "biome" | "oxfmt" | "prettier" | "deno" | "ruff" | "black" | "rustfmt" | "goimports"
        | "gofmt" => true,
        // nixfmt only formats Nix; accepting it under another language's key
        // would run it over Rust or TypeScript sources, so it is accepted only
        // under the key the value was configured under.
        "nixfmt" => lang == LangId::Nix,
        _ => false,
    };
    if !known {
        return Vec::new();
    }
    vec![ToolCandidate {
        tool: name.to_string(),
        source: "formatter config".to_string(),
        args: stdin_formatter_args(name, path),
        required: true,
    }]
}

fn explicit_checker_candidate(name: &str, file_str: &str) -> Vec<ToolCandidate> {
    match name {
        "none" | "off" | "false" => Vec::new(),
        "tsc" | "tsgo" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec![
                "--noEmit".to_string(),
                "--pretty".to_string(),
                "false".to_string(),
            ],
            required: true,
        }],
        "cargo" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec!["check".to_string(), "--message-format=json".to_string()],
            required: true,
        }],
        "go" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec!["vet".to_string(), file_str.to_string()],
            required: true,
        }],
        "biome" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec![
                "check".to_string(),
                "--reporter=json".to_string(),
                file_str.to_string(),
            ],
            required: true,
        }],
        "pyright" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec!["--outputjson".to_string(), file_str.to_string()],
            required: true,
        }],
        "ruff" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec![
                "check".to_string(),
                "--output-format=json".to_string(),
                file_str.to_string(),
            ],
            required: true,
        }],
        "staticcheck" => vec![ToolCandidate {
            tool: name.to_string(),
            source: "checker config".to_string(),
            args: vec!["-f".to_string(), "json".to_string(), file_str.to_string()],
            required: true,
        }],
        _ => Vec::new(),
    }
}

fn resolve_tool_candidates(
    candidates: Vec<ToolCandidate>,
    project_root: Option<&Path>,
) -> ToolDetection {
    if candidates.is_empty() {
        return ToolDetection::NotConfigured;
    }

    let mut missing_required = None;
    for candidate in candidates {
        if let Some(command) = resolve_candidate_tool(&candidate, project_root) {
            return ToolDetection::Found {
                tool: candidate.tool,
                command,
                args: candidate.args,
            };
        }
        if candidate.required && missing_required.is_none() {
            missing_required = Some(candidate.tool);
        }
    }

    match missing_required {
        Some(tool) => ToolDetection::NotInstalled { tool },
        None => ToolDetection::NotConfigured,
    }
}

fn checker_command(_candidate: &ToolCandidate, resolved: String) -> String {
    resolved
}

fn checker_args(candidate: &ToolCandidate) -> Vec<String> {
    if candidate.tool == "tsc" || candidate.tool == "tsgo" {
        vec![
            "--noEmit".to_string(),
            "--pretty".to_string(),
            "false".to_string(),
        ]
    } else {
        candidate.args.clone()
    }
}

fn detect_formatter_for_path(path: &Path, lang: LangId, config: &Config) -> ToolDetection {
    let root = config.project_root.as_deref();
    resolve_tool_candidates(
        formatter_candidates(
            lang,
            &config.formatter,
            FormatterConfigSearch::Project(root),
            path,
        ),
        root,
    )
}

fn detect_checker_for_path(path: &Path, lang: LangId, config: &Config) -> ToolDetection {
    let file_str = path.to_string_lossy().to_string();
    let candidates = checker_candidates(lang, config, &file_str);
    if candidates.is_empty() {
        return ToolDetection::NotConfigured;
    }

    let project_root = config.project_root.as_deref();
    let mut missing_required = None;
    for candidate in candidates {
        if let Some(command) = resolve_candidate_tool(&candidate, project_root) {
            let command = checker_command(&candidate, command);
            let args = checker_args(&candidate);
            return ToolDetection::Found {
                tool: candidate.tool,
                command,
                args,
            };
        }
        if candidate.required && missing_required.is_none() {
            missing_required = Some(candidate.tool);
        }
    }

    match missing_required {
        Some(tool) => ToolDetection::NotInstalled { tool },
        None => ToolDetection::NotConfigured,
    }
}

fn languages_in_project(project_root: &Path) -> HashSet<LangId> {
    aft_parse::callgraph::walk_project_files(
        project_root,
        if aft_db::read_fence::active() {
            crate::project_walk::IgnoreFileAccess::Fenced
        } else {
            crate::project_walk::IgnoreFileAccess::Allowed
        },
    )
    .filter_map(|path| detect_language(&path))
    .collect()
}

fn placeholder_file_for_language(project_root: &Path, lang: LangId) -> PathBuf {
    let filename = match lang {
        LangId::TypeScript => "aft-tool-detection.ts",
        LangId::Tsx => "aft-tool-detection.tsx",
        LangId::JavaScript => "aft-tool-detection.js",
        LangId::Python => "aft-tool-detection.py",
        LangId::Rust => "aft_tool_detection.rs",
        LangId::Go => "aft_tool_detection.go",
        LangId::C => "aft_tool_detection.c",
        LangId::Cpp => "aft_tool_detection.cpp",
        LangId::Cuda => "aft_tool_detection.cu",
        LangId::Metal => "aft_tool_detection.metal",
        LangId::Zig => "aft_tool_detection.zig",
        LangId::CSharp => "aft_tool_detection.cs",
        LangId::Bash => "aft_tool_detection.sh",
        LangId::Solidity => "aft_tool_detection.sol",
        LangId::Scss => "aft-tool-detection.scss",
        LangId::Vue => "aft-tool-detection.vue",
        LangId::Json => "aft-tool-detection.json",
        LangId::Scala => "aft-tool-detection.scala",
        LangId::Java => "aft-tool-detection.java",
        LangId::Ruby => "aft-tool-detection.rb",
        LangId::Kotlin => "aft-tool-detection.kt",
        LangId::Swift => "aft-tool-detection.swift",
        LangId::Php => "aft-tool-detection.php",
        LangId::Lua => "aft-tool-detection.lua",
        LangId::Luau => "aft-tool-detection.luau",
        LangId::SystemVerilog => "aft-tool-detection.sv",
        LangId::Hlsl => "aft-tool-detection.hlsl",
        LangId::Perl => "aft-tool-detection.pl",
        LangId::Html => "aft-tool-detection.html",
        LangId::Markdown => "aft-tool-detection.md",
        LangId::Yaml => "aft-tool-detection.yaml",
        LangId::Pascal => "aft-tool-detection.pas",
        LangId::R => "aft-tool-detection.R",
        LangId::Groovy => "aft-tool-detection.groovy",
        LangId::ObjC => "aft-tool-detection.m",
        LangId::Toml => "aft-tool-detection.toml",
        LangId::Nix => "aft-tool-detection.nix",
    };
    project_root.join(filename)
}

#[doc(hidden)]
pub fn install_hint(tool: &str) -> String {
    match tool {
        "biome" => {
            "Run `bun add -d --workspace-root @biomejs/biome` or install globally.".to_string()
        }
        "oxfmt" => "Run `npm install -D oxfmt` or install globally.".to_string(),
        "prettier" => "Run `npm install -D prettier` or install globally.".to_string(),
        "tsc" => "Run `npm install -D typescript` or install globally.".to_string(),
        "tsgo" => {
            "Run `npm install -D @typescript/native-preview` or install globally.".to_string()
        }
        "pyright" | "pyright-langserver" => "Install: `npm install -g pyright`".to_string(),
        "ruff" => {
            "Install: `pip install ruff` or your Python package manager equivalent.".to_string()
        }
        "black" => {
            "Install: `pip install black` or your Python package manager equivalent.".to_string()
        }
        "rustfmt" => "Install: `rustup component add rustfmt`".to_string(),
        "rust-analyzer" => "Install: `rustup component add rust-analyzer`".to_string(),
        "cargo" => "Install Rust from https://rustup.rs/.".to_string(),
        "go" => if cfg!(windows) {
            "Install Go from https://go.dev/dl/. Common install paths:\
                 C:\\Go\\bin, C:\\Program Files\\Go\\bin. \
                 GUI-launched editors often don't inherit login-shell PATH."
        } else {
            "Install Go from https://go.dev/dl/, or — if it's already installed —\
                 ensure its bin directory is on PATH (Homebrew typically uses\
                 /opt/homebrew/bin on Apple Silicon, /usr/local/bin on Intel macOS).\
                 GUI-launched editors often don't inherit login-shell PATH."
        }
        .to_string(),
        "gopls" => "Install: `go install golang.org/x/tools/gopls@latest`".to_string(),
        "bash-language-server" => "Install: `npm install -g bash-language-server`".to_string(),
        "yaml-language-server" => "Install: `npm install -g yaml-language-server`".to_string(),
        "typescript-language-server" => {
            "Install: `npm install -g typescript-language-server typescript`".to_string()
        }
        "deno" => "Install Deno from https://deno.com/.".to_string(),
        "goimports" => "Install: `go install golang.org/x/tools/cmd/goimports@latest`".to_string(),
        "staticcheck" => {
            "Install: `go install honnef.co/go/tools/cmd/staticcheck@latest`".to_string()
        }
        other => format!("Install `{other}` and ensure it is on PATH."),
    }
}

fn configured_tool_hint(tool: &str, source: &str) -> String {
    // GitHub issue #47: editors launched from a non-login GUI shell (Spotlight,
    // Dock, Alfred, etc.) often don't inherit the user's full PATH, so a tool
    // that's installed but lives under /opt/homebrew/bin, ~/.cargo/bin, or
    // similar can fail this lookup. We already check those well-known
    // locations in `resolve_tool_uncached`; if we still didn't find the tool,
    // it's genuinely missing OR sits in an unusual install prefix.
    //
    // Word the message so users know to check both "is it installed at all"
    // and "is it on AFT's PATH" — rather than implying definite absence.
    format!(
        "{tool} is configured in {source} but was not found on PATH or in common install locations. {}",
        install_hint(tool)
    )
}

fn missing_tool_warning(
    kind: &str,
    language: &str,
    candidate: &ToolCandidate,
    project_root: Option<&Path>,
) -> Option<MissingTool> {
    if !candidate.required || resolve_candidate_tool(candidate, project_root).is_some() {
        return None;
    }

    Some(MissingTool {
        kind: kind.to_string(),
        language: language.to_string(),
        tool: candidate.tool.clone(),
        hint: configured_tool_hint(&candidate.tool, &candidate.source),
    })
}

/// Detect configured formatters/checkers that are missing for languages present in the project.
pub fn detect_missing_tools(project_root: &Path, config: &Config) -> Vec<MissingTool> {
    let languages = languages_in_project(project_root);
    let mut warnings = Vec::new();
    let mut seen = HashSet::new();

    for lang in languages {
        let language = lang_key(lang);
        let placeholder = placeholder_file_for_language(project_root, lang);
        let file_str = placeholder.to_string_lossy().to_string();
        for candidate in formatter_candidates(
            lang,
            &config.formatter,
            FormatterConfigSearch::Project(config.project_root.as_deref()),
            &placeholder,
        ) {
            if let Some(warning) = missing_tool_warning(
                "formatter_not_installed",
                language,
                &candidate,
                config.project_root.as_deref(),
            ) {
                if seen.insert((
                    warning.kind.clone(),
                    warning.language.clone(),
                    warning.tool.clone(),
                )) {
                    warnings.push(warning);
                }
            }
        }

        for candidate in checker_candidates(lang, config, &file_str) {
            if let Some(warning) = missing_tool_warning(
                "checker_not_installed",
                language,
                &candidate,
                config.project_root.as_deref(),
            ) {
                if seen.insert((
                    warning.kind.clone(),
                    warning.language.clone(),
                    warning.tool.clone(),
                )) {
                    warnings.push(warning);
                }
            }
        }
    }

    warnings.sort_by(|left, right| {
        (&left.kind, &left.language, &left.tool).cmp(&(&right.kind, &right.language, &right.tool))
    });
    warnings
}

/// Detect the appropriate formatter command and arguments for a file.
///
/// Priority per language:
/// - TypeScript/JavaScript/TSX: biome, oxfmt, prettier or deno, by config file
/// - Python: ruff (fallback: black)
/// - Rust: rustfmt
/// - Go: goimports (fallback: gofmt)
///
/// The arguments make the formatter read stdin and write stdout.
/// Returns `None` if no formatter is available for the language.
pub fn detect_formatter(
    path: &Path,
    lang: LangId,
    config: &Config,
) -> Option<(String, Vec<String>)> {
    match detect_formatter_for_path(path, lang, config) {
        ToolDetection::Found { command, args, .. } => Some((command, args)),
        ToolDetection::NotConfigured | ToolDetection::NotInstalled { .. } => None,
    }
}

/// Check if any of the given config file names exist in the project root.
fn has_project_config(project_root: Option<&Path>, filenames: &[&str]) -> bool {
    let root = match project_root {
        Some(r) => r,
        None => return false,
    };
    filenames.iter().any(|f| look::exists(&root.join(f)))
}

fn has_pyproject_tool(project_root: Option<&Path>, tool_name: &str) -> bool {
    let Some(root) = project_root else {
        return false;
    };
    let Ok(source) = look::read_to_string(&root.join("pyproject.toml")) else {
        return false;
    };
    let Ok(config) = toml::from_str::<toml::Value>(&source) else {
        return false;
    };
    config
        .get("tool")
        .and_then(|tools| tools.get(tool_name))
        .is_some_and(toml::Value::is_table)
}

/// Detect whether a non-zero formatter exit was caused by the formatter
/// intentionally excluding the path (per its own config) rather than an
/// actual formatter or input error.
///
/// The patterns below come from real stderr output observed during
/// dogfooding. They're intentionally substring-based and case-insensitive
/// so minor formatter version differences in wording don't bypass the
/// check. Each pattern corresponds to a specific formatter's exclusion
/// signal:
/// - biome: `"No files were processed in the specified paths."`,
///   `"ignored by the configuration"`
/// - oxfmt: `"Expected at least one target file"`,
///   `"No files found matching the given patterns"`
/// - prettier: `"No files matching the pattern were found"`
/// - ruff: `"No Python files found under the given path(s)"`
/// - biome on stdin: `"The content was not formatted because ..."`
/// - black: `"No Python files are present to be formatted"`
///
/// AFT runs formatters on stdin, where most of them exit 0 and print an
/// excluded file back; `StdinFormatter::run` recognizes that case.
///
/// rustfmt and gofmt/goimports rarely scope-restrict and have no known
/// stable marker, so they're not detected here. They'll fall through to
/// the generic `"error"` reason — acceptable because they almost never
/// emit a path-exclusion exit in practice.
fn formatter_excluded_path(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    s.contains("no files were processed")
        || s.contains("ignored by the configuration")
        || s.contains("expected at least one target file")
        || s.contains("no files found matching the given patterns")
        || s.contains("no files matching the pattern")
        || s.contains("no python files")
        || s.contains("the content was not formatted because")
}

/// Format the text AFT has just saved to `path` with the detected formatter for
/// its language, and replace the file with the result if it still holds that
/// text. When formatting is skipped, the file is left alone.
///
/// Skip reasons:
/// - `"unsupported_language"` — language has no formatter support in AFT
/// - `"no_formatter_configured"` — `format_on_edit=false` or no formatter
///   detected for the language in the project
/// - `"formatter_not_installed"` — configured formatter binary missing on
///   PATH and not in project's `node_modules/.bin`
/// - `"formatter_version_check_timeout"` — Ruff did not answer its version check
///   before the probe deadline
/// - `"sandbox_unavailable"` — the request's policy refused the Ruff version launch
/// - `"formatter_excluded_path"` — formatter ran but refused to process this
///   path because the project formatter config (e.g. biome.json `files.includes`,
///   prettier `.prettierignore`) excludes it. NOT an error in AFT or the user's
///   formatter — the user told the formatter not to touch this path. Agents
///   should treat this as informational.
/// - `"timeout"` — formatter exceeded `formatter_timeout_secs`
/// - `"file_changed"` — someone else changed the file while the formatter ran,
///   so their version was kept
/// - `"file_deleted"` — someone else deleted the file while the formatter ran
/// - `"error"` — formatter exited non-zero with an unrecognized error
///   (likely a real bug in the user's input or the formatter itself), or its
///   result could not be written
pub fn auto_format(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    config: &Config,
    written: WrittenFile<'_>,
) -> FormatOutcome {
    auto_format_with(
        tool_policy,
        path,
        written,
        FormatInputs {
            enabled: config.format_on_edit,
            overrides: &config.formatter,
            search: FormatterConfigSearch::Project(config.project_root.as_deref()),
            working_dir: config.project_root.as_deref(),
            local_bin_root: config.project_root.as_deref(),
            timeout_secs: config.formatter_timeout_secs,
        },
    )
}

/// Use project formatting inside the session's project and user formatting outside it.
pub fn auto_format_write_target(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    config: &Config,
    written: WrittenFile<'_>,
) -> FormatOutcome {
    if let Some(target) = outside_format_target(path, config) {
        return auto_format_with(
            tool_policy,
            &target,
            written,
            FormatInputs {
                enabled: config.user_formatting.format_on_edit,
                overrides: &config.user_formatting.formatter,
                search: FormatterConfigSearch::OutsideAncestors,
                working_dir: target.parent(),
                // Use AFT's process PATH and known installs. Authorizing a
                // write does not let a repository or agent shell add to it.
                local_bin_root: None,
                timeout_secs: config.formatter_timeout_secs,
            },
        );
    }
    auto_format(tool_policy, path, config, written)
}

/// Whether writes to this target should attempt formatting.
#[doc(hidden)]
pub fn format_on_write_target(path: &Path, config: &Config) -> bool {
    if config.format_on_edit == config.user_formatting.format_on_edit {
        return config.format_on_edit;
    }
    if outside_format_target(path, config).is_some() {
        config.user_formatting.format_on_edit
    } else {
        config.format_on_edit
    }
}

fn outside_format_target(path: &Path, config: &Config) -> Option<PathBuf> {
    use crate::path_identity::normalize_path;
    use crate::system_temp::resolve_with_existing_ancestors;

    let root = config.project_root.as_deref()?;
    let target = normalize_path(&resolve_with_existing_ancestors(path));
    let root = normalize_path(&resolve_with_existing_ancestors(root));
    (!target.starts_with(root)).then_some(target)
}

struct FormatInputs<'a> {
    enabled: bool,
    overrides: &'a HashMap<String, String>,
    search: FormatterConfigSearch<'a>,
    // The formatter starts here even when AFT finds the formatter's config higher up.
    working_dir: Option<&'a Path>,
    local_bin_root: Option<&'a Path>,
    timeout_secs: u32,
}

fn auto_format_with(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    written: WrittenFile<'_>,
    inputs: FormatInputs<'_>,
) -> FormatOutcome {
    if aft_db::read_fence::remote_mutation() {
        return FormatOutcome::skipped("sandbox_unavailable");
    }
    // Check if formatting is disabled via plugin config
    if !inputs.enabled {
        return FormatOutcome::skipped("no_formatter_configured");
    }

    // Formatters tell the language by the file's name, but look for settings
    // and ignore rules from its folder. So only the name comes from the link:
    // settings beside the link are not meant for the file.
    let named_like_link = written
        .language_link
        .and_then(Path::file_name)
        .map(|name| path.with_file_name(name));
    let named = named_like_link.as_deref().unwrap_or(path);

    let lang = match detect_language(named) {
        Some(l) => l,
        None => {
            log::debug!("format: {} (skipped: unsupported_language)", path.display());
            return FormatOutcome::skipped("unsupported_language");
        }
    };
    if !has_formatter_support(lang) {
        log::debug!("format: {} (skipped: unsupported_language)", path.display());
        return FormatOutcome::skipped("unsupported_language");
    }

    let candidates = formatter_candidates(lang, inputs.overrides, inputs.search, named);
    let (formatter_tool, cmd, args) =
        match resolve_tool_candidates(candidates, inputs.local_bin_root) {
            ToolDetection::Found {
                tool,
                command,
                args,
            } => (tool, command, args),
            ToolDetection::NotConfigured => {
                log::debug!(
                    "format: {} (skipped: no_formatter_configured)",
                    path.display()
                );
                return FormatOutcome::skipped("no_formatter_configured");
            }
            ToolDetection::NotInstalled { tool } => {
                crate::slog_warn!(
                    "format: {} (skipped: formatter_not_installed: {})",
                    path.display(),
                    tool
                );
                return FormatOutcome::skipped("formatter_not_installed");
            }
        };

    // Ruff's pre-0.1.2 formatter is only a stub. Do this version probe here,
    // immediately before the user/agent-initiated format operation—not during
    // configure or warm-time availability detection. The availability cache
    // makes a burst of formats probe once for this project generation.
    if formatter_tool == "ruff" {
        match ruff_format_available(tool_policy, inputs.local_bin_root) {
            RuffAvailability::Available => {}
            RuffAvailability::Unavailable => {
                crate::slog_warn!(
                    "format: {} (skipped: formatter_not_installed: ruff; version gate requires >= 0.1.2)",
                    path.display()
                );
                return FormatOutcome::skipped("formatter_not_installed");
            }
            RuffAvailability::Unknown => {
                crate::slog_warn!(
                    "format: {} (skipped: formatter_version_check_timeout: ruff)",
                    path.display()
                );
                return FormatOutcome::skipped("formatter_version_check_timeout");
            }
            RuffAvailability::Refused => {
                crate::slog_warn!(
                    "format: {} (skipped: sandbox_unavailable: Ruff version launch refused)",
                    path.display()
                );
                return FormatOutcome::skipped("sandbox_unavailable");
            }
        }
    }

    let formatter = StdinFormatter {
        tool: &formatter_tool,
        command: &cmd,
        args: &args,
        path: named,
        working_dir: inputs.working_dir,
        timeout_secs: inputs.timeout_secs,
    };
    match formatter.run(tool_policy, written) {
        Ok(StdinResult::Formatted(text)) => match install(path, written, &text) {
            Ok(InstallOutcome::Installed(warnings)) => {
                crate::slog_info!("format: {} ({})", path.display(), cmd);
                FormatOutcome {
                    formatted: true,
                    skipped_reason: None,
                    text: Some(text),
                    warnings,
                }
            }
            Ok(InstallOutcome::Changed) => {
                crate::slog_info!("format: {} (skipped: file_changed)", path.display());
                FormatOutcome::skipped("file_changed")
            }
            Ok(InstallOutcome::Deleted) => {
                crate::slog_info!("format: {} (skipped: file_deleted)", path.display());
                FormatOutcome::skipped("file_deleted")
            }
            Err(error) => {
                crate::slog_warn!("format: {} (skipped: error: {error})", path.display());
                FormatOutcome::skipped("error")
            }
        },
        Ok(StdinResult::Excluded) => {
            crate::slog_info!(
                "format: {} (skipped: formatter_excluded_path)",
                path.display()
            );
            FormatOutcome::skipped("formatter_excluded_path")
        }
        Err(FormatError::Timeout { .. }) => {
            crate::slog_warn!("format: {} (skipped: timeout)", path.display());
            FormatOutcome::skipped("timeout")
        }
        Err(FormatError::NotFound { .. }) => {
            crate::slog_warn!(
                "format: {} (skipped: formatter_not_installed)",
                path.display()
            );
            FormatOutcome::skipped("formatter_not_installed")
        }
        Err(FormatError::Failed { stderr, .. }) => {
            // Distinguish "formatter intentionally ignored this path" from
            // "formatter actually errored". Many formatters scope themselves
            // to a project subtree (biome.json `files.includes`, prettier
            // `.prettierignore`, ruff `[tool.ruff]` config) and exit non-zero
            // when invoked on a path outside that scope. From AFT's perspective
            // that's not an error — the user told the formatter not to touch
            // this path. But the previous code returned a generic `"error"`
            // skip reason and logged at `debug` (silent under default
            // RUST_LOG=info), so the agent had no signal that the file
            // landed unformatted. Detect the common stderr fingerprints and
            // return a distinct, surfaced skip reason.
            if formatter_excluded_path(&stderr) {
                crate::slog_info!(
                    "format: {} (skipped: formatter_excluded_path; stderr: {})",
                    path.display(),
                    stderr.lines().next().unwrap_or("").trim()
                );
                return FormatOutcome::skipped("formatter_excluded_path");
            }
            crate::slog_warn!(
                "format: {} (skipped: error: {})",
                path.display(),
                stderr.lines().next().unwrap_or("unknown").trim()
            );
            FormatOutcome::skipped("error")
        }
        Err(FormatError::UnsupportedLanguage) => {
            log::debug!("format: {} (skipped: unsupported_language)", path.display());
            FormatOutcome::skipped("unsupported_language")
        }
    }
}

/// Spawn a subprocess and capture output regardless of exit code.
///
/// Unlike `run_external_tool`, this does NOT treat non-zero exit as an error —
/// type checkers return non-zero when they find issues, which is expected.
/// Returns `FormatError::NotFound` when the binary isn't on PATH, and
/// `FormatError::Timeout` if the deadline is exceeded.
pub fn run_external_tool_capture(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    command: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    timeout_secs: u32,
) -> Result<ExternalToolResult, FormatError> {
    let outcome = tool_policy
        .run(ToolCommand::external(
            command,
            args,
            working_dir,
            timeout_secs,
        ))
        .into_result(command)?;
    Ok(ExternalToolResult {
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        exit_code: outcome.status.code().unwrap_or(-1),
        truncated: outcome.truncated,
    })
}

// ============================================================================
// Type-checker validation (R017)
// ============================================================================

/// A structured error from a type checker.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ValidationError {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub message: String,
    pub severity: String,
}

/// Checker results remain attached to the existing per-file response entries.
pub(crate) struct FileValidation {
    path: PathBuf,
    errors: Vec<ValidationError>,
    skipped_reason: Option<String>,
}

#[doc(hidden)]
pub struct BatchValidation {
    files: Vec<FileValidation>,
    checkers: Vec<String>,
}

impl BatchValidation {
    #[doc(hidden)]
    pub fn append_to(&self, path: &Path, entry: &mut serde_json::Value) {
        if let Some(file) = self.files.iter().find(|file| file.path == path) {
            entry["validation_errors"] = serde_json::json!(file.errors);
            if let Some(reason) = &file.skipped_reason {
                entry["validate_skipped_reason"] = serde_json::json!(reason);
            }
        }
    }

    #[doc(hidden)]
    pub fn summary(&self) -> String {
        let error_count = |file: &FileValidation| {
            file.errors
                .iter()
                .filter(|error| error.severity == "error")
                .count()
        };
        let errors = self.files.iter().map(error_count).sum::<usize>();
        let suffix = |count| if count == 1 { "" } else { "s" };
        let mut summary = format!(
            "type check: {errors} error{} in {} of {} file{} ({})",
            suffix(errors),
            self.files
                .iter()
                .filter(|file| error_count(file) > 0)
                .count(),
            self.files.len(),
            suffix(self.files.len()),
            if self.checkers.is_empty() {
                "none".to_string()
            } else {
                self.checkers.join(", ")
            },
        );
        let skipped = self
            .files
            .iter()
            .filter(|file| file.skipped_reason.is_some())
            .count();
        if skipped > 0 {
            let mut reasons: Vec<&str> = self
                .files
                .iter()
                .filter_map(|file| file.skipped_reason.as_deref())
                .collect();
            reasons.sort_unstable();
            reasons.dedup();
            summary.push_str(&format!(
                "; {skipped} file{} unchecked ({})",
                suffix(skipped),
                reasons.join(", ")
            ));
        }
        summary
    }
}

struct CheckerBatch {
    command: String,
    tool: String,
    root: Option<PathBuf>,
    args: Vec<String>,
    file_args: bool,
    files: Vec<usize>,
}

/// Run each resolved checker once against the final project state. The root is
/// the configured project root, just as in single-file validation; detection is
/// deliberately delayed so edits to checker configuration are also visible.
#[cfg(all(unix, feature = "test-support"))]
#[doc(hidden)]
pub fn first_batch_skip_reason_for_test(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    paths: &[PathBuf],
    config: &Config,
) -> Option<String> {
    validate_full_batch(tool_policy, paths, config).files[0]
        .skipped_reason
        .clone()
}

pub(crate) fn validate_full_batch(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    paths: &[PathBuf],
    config: &Config,
) -> BatchValidation {
    let mut validation = BatchValidation {
        files: Vec::new(),
        checkers: Vec::new(),
    };
    let mut batches: Vec<CheckerBatch> = Vec::new();
    for path in paths {
        if validation.files.iter().any(|file| file.path == *path) {
            continue;
        }
        let index = validation.files.len();
        validation.files.push(FileValidation {
            path: path.clone(),
            errors: Vec::new(),
            skipped_reason: None,
        });
        let Some(lang) = detect_language(path).filter(|lang| has_checker_support(*lang)) else {
            validation.files[index].skipped_reason = Some("unsupported_language".to_string());
            continue;
        };
        let (command, tool, mut args) = match detect_checker_for_path(path, lang, config) {
            ToolDetection::Found {
                command,
                tool,
                args,
            } => (command, tool, args),
            ToolDetection::NotConfigured => {
                validation.files[index].skipped_reason = Some("no_checker_configured".to_string());
                continue;
            }
            ToolDetection::NotInstalled { .. } => {
                validation.files[index].skipped_reason = Some("checker_not_installed".to_string());
                continue;
            }
        };
        // Strip only a known positional file argument, not arbitrary flags.
        let file_args = matches!(
            tool.as_str(),
            "biome" | "pyright" | "ruff" | "go" | "staticcheck"
        );
        if file_args {
            debug_assert_eq!(
                args.last().map(String::as_str),
                Some(path.to_string_lossy().as_ref())
            );
            args.pop();
        }
        let root = config.project_root.clone();
        if let Some(batch) = batches.iter_mut().find(|batch| {
            batch.command == command
                && batch.root == root
                && batch.args == args
                && batch.file_args == file_args
        }) {
            batch.files.push(index);
        } else {
            batches.push(CheckerBatch {
                command,
                tool,
                root,
                args,
                file_args,
                files: vec![index],
            });
        }
    }

    // Go's named-file mode accepts several files only from the same directory.
    // Across packages, retain one invocation per file instead of constructing
    // an invalid package or broadening the check to every file in a directory.
    let batches = batches
        .into_iter()
        .flat_map(|batch| {
            let first_parent = validation.files[batch.files[0]].path.parent();
            if matches!(batch.tool.as_str(), "go" | "staticcheck")
                && batch
                    .files
                    .iter()
                    .any(|index| validation.files[*index].path.parent() != first_parent)
            {
                batch
                    .files
                    .iter()
                    .map(|index| CheckerBatch {
                        command: batch.command.clone(),
                        tool: batch.tool.clone(),
                        root: batch.root.clone(),
                        args: batch.args.clone(),
                        file_args: batch.file_args,
                        files: vec![*index],
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![batch]
            }
        })
        .collect::<Vec<_>>();
    for batch in batches {
        let label = match batch.tool.as_str() {
            "cargo" => "cargo check",
            "go" => "go vet",
            tool => tool,
        }
        .to_string();
        if !validation.checkers.contains(&label) {
            validation.checkers.push(label);
        }
        let mut args = batch.args;
        if batch.file_args {
            args.extend(
                batch
                    .files
                    .iter()
                    .map(|index| validation.files[*index].path.to_string_lossy().into_owned()),
            );
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = run_external_tool_capture(
            tool_policy,
            &batch.command,
            &arg_refs,
            batch.root.as_deref(),
            config.type_checker_timeout_secs,
        );
        let skipped_reason = match result {
            Ok(result) => {
                let mut found_diagnostics = false;
                for index in &batch.files {
                    let file = &mut validation.files[*index];
                    file.errors = parse_checker_output(
                        &result.stdout,
                        &result.stderr,
                        &file.path,
                        &batch.command,
                    );
                    // The single-file parsers allow suffix matches for relative
                    // compiler paths. In a batch that could attribute a sibling
                    // file's error twice, so resolve the reported path at the
                    // actual checker root before attaching it to an entry.
                    let expected_path = file
                        .path
                        .canonicalize()
                        .unwrap_or_else(|_| file.path.clone());
                    file.errors.retain(|error| {
                        let normalized = normalize_path_for_compare(&error.file);
                        let reported = Path::new(&normalized);
                        let resolved = if reported.is_absolute() {
                            reported.to_path_buf()
                        } else if let Some(root) = &batch.root {
                            root.join(reported)
                        } else {
                            reported.to_path_buf()
                        };
                        resolved.canonicalize().unwrap_or(resolved) == expected_path
                    });
                    found_diagnostics |= !file.errors.is_empty();
                }
                // A nonzero exit caused by another touched file does not make
                // the clean members of the batch "unchecked".
                if result.truncated || (result.exit_code != 0 && !found_diagnostics) {
                    log::debug!(
                        "validate: {} (skipped: error: {})",
                        batch.command,
                        output_tail_summary(&result.stdout, &result.stderr, result.truncated)
                    );
                    Some("error")
                } else {
                    None
                }
            }
            Err(FormatError::Timeout { .. }) => Some("timeout"),
            Err(FormatError::NotFound { .. }) => Some("checker_not_installed"),
            Err(FormatError::Failed { .. }) => Some("error"),
            Err(FormatError::UnsupportedLanguage) => Some("unsupported_language"),
        };
        if let Some(reason) = skipped_reason {
            for index in batch.files {
                validation.files[index].skipped_reason = Some(reason.to_string());
            }
        }
    }
    validation.checkers.sort();
    validation
}

/// Detect the appropriate type checker command and arguments for a file.
///
/// Returns `(command, args)` for the type checker. The `--noEmit` / equivalent
/// flags ensure no output files are produced.
///
/// Supported:
/// - TypeScript/JavaScript/TSX → `tsc --noEmit` (or `tsgo --noEmit` when explicitly configured)
/// - Python → `pyright`
/// - Rust → `cargo check`
/// - Go → `go vet`
pub fn detect_type_checker(
    path: &Path,
    lang: LangId,
    config: &Config,
) -> Option<(String, Vec<String>)> {
    match detect_checker_for_path(path, lang, config) {
        ToolDetection::Found { command, args, .. } => Some((command, args)),
        ToolDetection::NotConfigured | ToolDetection::NotInstalled { .. } => None,
    }
}

/// Parse type checker output into structured validation errors.
///
/// Handles output formats from tsc, pyright (JSON), cargo check (JSON), and go vet.
/// Filters to errors related to the edited file where feasible.
pub fn parse_checker_output(
    stdout: &str,
    stderr: &str,
    file: &Path,
    checker: &str,
) -> Vec<ValidationError> {
    let checker_name = checker_executable_name(checker);
    match checker_name.as_str() {
        "npx" | "tsc" | "tsgo" => parse_tsc_output(stdout, stderr, file),
        "biome" => parse_biome_output(stdout, stderr, file),
        "pyright" => parse_pyright_output(stdout, file),
        "ruff" => parse_ruff_output(stdout, stderr, file),
        "cargo" => parse_cargo_output(stdout, stderr, file),
        "go" => parse_go_vet_output(stderr, file),
        "staticcheck" => parse_staticcheck_output(stdout, stderr, file),
        _ => Vec::new(),
    }
}

fn checker_executable_name(checker: &str) -> String {
    let name = checker
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(checker)
        .to_ascii_lowercase();

    for suffix in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }

    name
}

fn normalize_path_for_compare(path: &str) -> String {
    path.trim_start_matches("file://")
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn diagnostic_path_matches(file: &Path, diagnostic_file: &str) -> bool {
    if diagnostic_file.is_empty() {
        return true;
    }

    let file_str = normalize_path_for_compare(&file.to_string_lossy());
    let diagnostic_str = normalize_path_for_compare(diagnostic_file);
    file_str == diagnostic_str
        || file_str.ends_with(&diagnostic_str)
        || diagnostic_str.ends_with(&file_str)
}

fn line_column_for_byte_offset(source: &str, offset: usize) -> (u32, u32) {
    let mut line = 1u32;
    let mut column = 1u32;
    for (idx, ch) in source.char_indices() {
        if idx >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn json_string_at<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}

fn json_u32_at(value: &serde_json::Value, path: &[&str]) -> Option<u32> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_u64().map(|n| n as u32)
}

fn json_location_path(value: &serde_json::Value) -> Option<&str> {
    json_string_at(value, &["location", "path", "file"])
        .or_else(|| json_string_at(value, &["location", "path"]))
        .or_else(|| json_string_at(value, &["filename"]))
        .or_else(|| json_string_at(value, &["file"]))
}

fn diagnostic_message(value: &serde_json::Value) -> String {
    json_string_at(value, &["description"])
        .or_else(|| json_string_at(value, &["message"]))
        .or_else(|| json_string_at(value, &["text"]))
        .or_else(|| json_string_at(value, &["category"]))
        .unwrap_or("unknown error")
        .to_string()
}

/// Parse tsc output lines like: `path(line,col): error TSxxxx: message`
fn parse_tsc_output(stdout: &str, stderr: &str, file: &Path) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let file_str = file.to_string_lossy();
    // tsc writes diagnostics to stdout (with --pretty false)
    let combined = format!("{}{}", stdout, stderr);
    for line in combined.lines() {
        // Format: path(line,col): severity TSxxxx: message
        // or: path(line,col): severity: message
        if let Some((loc, rest)) = line.split_once("): ") {
            // Check if this error is for our file (compare filename part)
            let file_part = loc.split('(').next().unwrap_or("");
            if !file_str.ends_with(file_part)
                && !file_part.ends_with(&*file_str)
                && file_part != &*file_str
            {
                continue;
            }

            // Parse (line,col) from the location part
            let coords = loc.split('(').last().unwrap_or("");
            let parts: Vec<&str> = coords.split(',').collect();
            let line_num: u32 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
            let col_num: u32 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);

            // Parse severity and message
            let (severity, message) = if let Some(msg) = rest.strip_prefix("error ") {
                ("error".to_string(), msg.to_string())
            } else if let Some(msg) = rest.strip_prefix("warning ") {
                ("warning".to_string(), msg.to_string())
            } else {
                ("error".to_string(), rest.to_string())
            };

            errors.push(ValidationError {
                file: file_part.to_string(),
                line: line_num,
                column: col_num,
                message,
                severity,
            });
        }
    }
    errors
}

fn parse_biome_output(stdout: &str, stderr: &str, file: &Path) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for output in [stdout, stderr] {
        let trimmed = output.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            parse_biome_json_value(&json, file, &mut errors);
        }
    }
    errors
}

fn parse_biome_json_value(
    json: &serde_json::Value,
    file: &Path,
    errors: &mut Vec<ValidationError>,
) {
    let diagnostics: Vec<&serde_json::Value> = if let Some(diags) = json
        .get("diagnostics")
        .and_then(|diagnostics| diagnostics.as_array())
    {
        diags.iter().collect()
    } else if let Some(diags) = json.as_array() {
        diags.iter().collect()
    } else {
        Vec::new()
    };

    let source = look::read_to_string(file).ok();
    for diag in diagnostics {
        if let Some(diag_file) = json_location_path(diag) {
            if !diagnostic_path_matches(file, diag_file) {
                continue;
            }
        }

        let (line, column) = biome_line_column(diag, source.as_deref());
        errors.push(ValidationError {
            file: json_location_path(diag)
                .map(str::to_string)
                .unwrap_or_else(|| file.to_string_lossy().into_owned()),
            line,
            column,
            message: diagnostic_message(diag),
            severity: diag
                .get("severity")
                .and_then(|severity| severity.as_str())
                .unwrap_or("error")
                .to_lowercase(),
        });
    }
}

fn biome_line_column(diag: &serde_json::Value, source: Option<&str>) -> (u32, u32) {
    if let Some(line) =
        json_u32_at(diag, &["location", "line"]).or_else(|| json_u32_at(diag, &["line"]))
    {
        let column = json_u32_at(diag, &["location", "column"])
            .or_else(|| json_u32_at(diag, &["column"]))
            .unwrap_or(0);
        return (line, column);
    }

    let offset = diag
        .get("location")
        .and_then(|location| location.get("span"))
        .and_then(|span| span.as_array())
        .and_then(|span| span.first())
        .and_then(|offset| offset.as_u64())
        .map(|offset| offset as usize);

    match (source, offset) {
        (Some(source), Some(offset)) => line_column_for_byte_offset(source, offset),
        _ => (0, 0),
    }
}

fn parse_ruff_output(stdout: &str, stderr: &str, file: &Path) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for output in [stdout, stderr] {
        let trimmed = output.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            parse_ruff_json_value(&json, file, &mut errors);
        }
    }
    errors
}

fn parse_ruff_json_value(json: &serde_json::Value, file: &Path, errors: &mut Vec<ValidationError>) {
    let diagnostics: Vec<&serde_json::Value> = if let Some(diags) = json.as_array() {
        diags.iter().collect()
    } else if let Some(diags) = json.get("diagnostics").and_then(|d| d.as_array()) {
        diags.iter().collect()
    } else {
        Vec::new()
    };

    for diag in diagnostics {
        let diag_file = diag
            .get("filename")
            .and_then(|filename| filename.as_str())
            .unwrap_or("");
        if !diagnostic_path_matches(file, diag_file) {
            continue;
        }

        let message = match (
            diag.get("code").and_then(|code| code.as_str()),
            diag.get("message").and_then(|message| message.as_str()),
        ) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (None, Some(message)) => message.to_string(),
            (Some(code), None) => code.to_string(),
            (None, None) => "unknown error".to_string(),
        };

        errors.push(ValidationError {
            file: if diag_file.is_empty() {
                file.to_string_lossy().into_owned()
            } else {
                diag_file.to_string()
            },
            line: json_u32_at(diag, &["location", "row"])
                .or_else(|| json_u32_at(diag, &["location", "line"]))
                .unwrap_or(0),
            column: json_u32_at(diag, &["location", "column"]).unwrap_or(0),
            message,
            severity: diag
                .get("severity")
                .and_then(|severity| severity.as_str())
                .unwrap_or("error")
                .to_lowercase(),
        });
    }
}

/// Parse pyright JSON output.
fn parse_pyright_output(stdout: &str, file: &Path) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    // pyright --outputjson emits JSON with generalDiagnostics array
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(stdout) {
        if let Some(diags) = json.get("generalDiagnostics").and_then(|d| d.as_array()) {
            for diag in diags {
                // Filter to our file
                let diag_file = diag.get("file").and_then(|f| f.as_str()).unwrap_or("");
                if !diagnostic_path_matches(file, diag_file) {
                    continue;
                }

                let line_num = diag
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line"))
                    .and_then(|l| l.as_u64())
                    .unwrap_or(0) as u32;
                let col_num = diag
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("character"))
                    .and_then(|c| c.as_u64())
                    .unwrap_or(0) as u32;
                let message = diag
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown error")
                    .to_string();
                let severity = diag
                    .get("severity")
                    .and_then(|s| s.as_str())
                    .unwrap_or("error")
                    .to_lowercase();

                errors.push(ValidationError {
                    file: if diag_file.is_empty() {
                        file.to_string_lossy().into_owned()
                    } else {
                        diag_file.to_string()
                    },
                    line: line_num + 1,  // pyright uses 0-indexed lines
                    column: col_num + 1, // pyright uses 0-indexed columns
                    message,
                    severity,
                });
            }
        }
    }
    errors
}

/// Parse cargo check JSON output, filtering to errors in the target file.
fn parse_cargo_output(stdout: &str, _stderr: &str, file: &Path) -> Vec<ValidationError> {
    let file_str = file.to_string_lossy();
    parse_cargo_messages(stdout)
        .into_iter()
        .filter(|error| {
            file_str.ends_with(&error.file)
                || error.file.ends_with(&*file_str)
                || error.file == file_str
        })
        .collect()
}

#[doc(hidden)]
pub fn parse_cargo_messages(stdout: &str) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    for line in stdout.lines() {
        if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) {
            if msg.get("reason").and_then(|r| r.as_str()) != Some("compiler-message") {
                continue;
            }
            let message_obj = match msg.get("message") {
                Some(m) => m,
                None => continue,
            };

            let level = message_obj
                .get("level")
                .and_then(|l| l.as_str())
                .unwrap_or("error");

            // Only include errors and warnings, skip notes/help
            if level != "error" && level != "warning" {
                continue;
            }

            let text = message_obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error")
                .to_string();

            // Find the primary span for our file
            if let Some(spans) = message_obj.get("spans").and_then(|s| s.as_array()) {
                for span in spans {
                    let span_file = span.get("file_name").and_then(|f| f.as_str()).unwrap_or("");
                    let is_primary = span
                        .get("is_primary")
                        .and_then(|p| p.as_bool())
                        .unwrap_or(false);

                    if !is_primary {
                        continue;
                    }

                    let line_num =
                        span.get("line_start").and_then(|l| l.as_u64()).unwrap_or(0) as u32;
                    let col_num = span
                        .get("column_start")
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0) as u32;

                    errors.push(ValidationError {
                        file: span_file.to_string(),
                        line: line_num,
                        column: col_num,
                        message: text.clone(),
                        severity: level.to_string(),
                    });
                }
            }
        }
    }
    errors
}

/// Parse go vet output lines like: `path:line:col: message`
fn parse_go_vet_output(stderr: &str, file: &Path) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let pattern =
        regex::Regex::new(r"^(?P<file>.+?):(?P<line>\d+)(?::(?P<col>\d+))?:\s*(?P<message>.*)$")
            .expect("valid go vet diagnostic regex");

    for line in stderr.lines() {
        let Some(captures) = pattern.captures(line) else {
            continue;
        };

        let err_file = captures
            .name("file")
            .map(|m| m.as_str())
            .unwrap_or("")
            .trim();
        if !diagnostic_path_matches(file, err_file) {
            continue;
        }

        errors.push(ValidationError {
            file: err_file.to_string(),
            line: captures
                .name("line")
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0),
            column: captures
                .name("col")
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0),
            message: captures
                .name("message")
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_else(|| "unknown error".to_string()),
            severity: "error".to_string(),
        });
    }
    errors
}

fn parse_staticcheck_output(stdout: &str, stderr: &str, file: &Path) -> Vec<ValidationError> {
    let combined = format!("{}\n{}", stdout, stderr);
    let trimmed = combined.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut errors = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
        parse_staticcheck_json_value(&json, file, &mut errors);
        return errors;
    }

    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(line) {
            parse_staticcheck_json_value(&json, file, &mut errors);
        }
    }

    errors
}

fn parse_staticcheck_json_value(
    json: &serde_json::Value,
    file: &Path,
    errors: &mut Vec<ValidationError>,
) {
    if let Some(diags) = json.as_array() {
        for diag in diags {
            parse_staticcheck_diag(diag, file, errors);
        }
    } else if let Some(diags) = json.get("diagnostics").and_then(|d| d.as_array()) {
        for diag in diags {
            parse_staticcheck_diag(diag, file, errors);
        }
    } else if let Some(diags) = json.get("issues").and_then(|d| d.as_array()) {
        for diag in diags {
            parse_staticcheck_diag(diag, file, errors);
        }
    } else {
        parse_staticcheck_diag(json, file, errors);
    }
}

fn parse_staticcheck_diag(
    diag: &serde_json::Value,
    file: &Path,
    errors: &mut Vec<ValidationError>,
) {
    let diag_file = json_string_at(diag, &["location", "file"])
        .or_else(|| json_string_at(diag, &["file"]))
        .unwrap_or("");
    if !diagnostic_path_matches(file, diag_file) {
        return;
    }

    let message = match (
        diag.get("code").and_then(|code| code.as_str()),
        diag.get("message").and_then(|message| message.as_str()),
    ) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (None, Some(message)) => message.to_string(),
        (Some(code), None) => code.to_string(),
        (None, None) => "unknown error".to_string(),
    };

    errors.push(ValidationError {
        file: if diag_file.is_empty() {
            file.to_string_lossy().into_owned()
        } else {
            diag_file.to_string()
        },
        line: json_u32_at(diag, &["location", "line"])
            .or_else(|| json_u32_at(diag, &["line"]))
            .unwrap_or(0),
        column: json_u32_at(diag, &["location", "column"])
            .or_else(|| json_u32_at(diag, &["column"]))
            .unwrap_or(0),
        message,
        severity: diag
            .get("severity")
            .and_then(|severity| severity.as_str())
            .unwrap_or("error")
            .to_lowercase(),
    });
}

fn output_tail_summary(stdout: &str, stderr: &str, truncated: bool) -> String {
    let mut parts = Vec::new();
    if let Some(tail) = short_output_tail(stderr) {
        parts.push(format!("stderr: {tail}"));
    }
    if let Some(tail) = short_output_tail(stdout) {
        parts.push(format!("stdout: {tail}"));
    }
    if truncated {
        parts.push("output truncated".to_string());
    }

    if parts.is_empty() {
        "no output".to_string()
    } else {
        parts.join("; ")
    }
}

fn short_output_tail(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut lines: Vec<&str> = trimmed.lines().rev().take(3).collect();
    lines.reverse();
    let mut tail = lines.join(" | ");
    const MAX_TAIL_CHARS: usize = 500;
    if tail.len() > MAX_TAIL_CHARS {
        let start = tail.floor_char_boundary(tail.len().saturating_sub(MAX_TAIL_CHARS));
        tail = format!("…{}", &tail[start..]);
    }
    Some(tail)
}

/// Run the project's type checker and return structured validation errors.
///
/// Returns `(errors, skip_reason)`:
/// - `(errors, None)` — checker ran, errors may be empty (= valid code)
/// - `([], Some(reason))` — checker was skipped
/// - `(errors, Some("error"))` — captured output was cut; errors are incomplete
///
/// Skip reasons: `"unsupported_language"`, `"no_checker_configured"`,
/// `"checker_not_installed"`, `"timeout"`, `"error"`
pub fn validate_full(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    config: &Config,
) -> (Vec<ValidationError>, Option<String>) {
    if aft_db::read_fence::remote_mutation() {
        return (Vec::new(), Some("sandbox_unavailable".into()));
    }
    let lang = match detect_language(path) {
        Some(l) => l,
        None => {
            log::debug!(
                "validate: {} (skipped: unsupported_language)",
                path.display()
            );
            return (Vec::new(), Some("unsupported_language".to_string()));
        }
    };
    if !has_checker_support(lang) {
        log::debug!(
            "validate: {} (skipped: unsupported_language)",
            path.display()
        );
        return (Vec::new(), Some("unsupported_language".to_string()));
    }

    let (cmd, args) = match detect_checker_for_path(path, lang, config) {
        ToolDetection::Found { command, args, .. } => (command, args),
        ToolDetection::NotConfigured => {
            log::debug!(
                "validate: {} (skipped: no_checker_configured)",
                path.display()
            );
            return (Vec::new(), Some("no_checker_configured".to_string()));
        }
        ToolDetection::NotInstalled { tool } => {
            crate::slog_warn!(
                "validate: {} (skipped: checker_not_installed: {})",
                path.display(),
                tool
            );
            return (Vec::new(), Some("checker_not_installed".to_string()));
        }
    };

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

    // Type checkers may need to run from the project root
    let working_dir = config.project_root.as_deref();

    match run_external_tool_capture(
        tool_policy,
        &cmd,
        &arg_refs,
        working_dir,
        config.type_checker_timeout_secs,
    ) {
        Ok(result) => {
            let errors = parse_checker_output(&result.stdout, &result.stderr, path, &cmd);
            if result.exit_code != 0 && errors.is_empty() {
                let summary = output_tail_summary(&result.stdout, &result.stderr, result.truncated);
                log::debug!(
                    "validate: {} (skipped: error: checker exited {} with {})",
                    path.display(),
                    result.exit_code,
                    summary
                );
                return (Vec::new(), Some("error".to_string()));
            }
            log::debug!(
                "validate: {} ({}, {} errors)",
                path.display(),
                cmd,
                errors.len()
            );
            (errors, result.truncated.then(|| "error".to_string()))
        }
        Err(FormatError::Timeout { .. }) => {
            crate::slog_error!("validate: {} (skipped: timeout)", path.display());
            (Vec::new(), Some("timeout".to_string()))
        }
        Err(FormatError::NotFound { .. }) => {
            crate::slog_warn!(
                "validate: {} (skipped: checker_not_installed)",
                path.display()
            );
            (Vec::new(), Some("checker_not_installed".to_string()))
        }
        Err(FormatError::Failed { stderr, .. }) => {
            log::debug!(
                "validate: {} (skipped: error: {})",
                path.display(),
                stderr.lines().next().unwrap_or("unknown")
            );
            (Vec::new(), Some("error".to_string()))
        }
        Err(FormatError::UnsupportedLanguage) => {
            log::debug!(
                "validate: {} (skipped: unsupported_language)",
                path.display()
            );
            (Vec::new(), Some("unsupported_language".to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nixfmt_is_a_configured_formatter_candidate() {
        use super::{formatter_candidates, FormatterConfigSearch};
        use crate::parser::LangId;

        assert!(super::has_formatter_support(LangId::Nix));
        assert!(!super::has_checker_support(LangId::Nix));

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("flake.nix");
        let nix = HashMap::from([("nix".to_string(), "nixfmt".to_string())]);
        for search in [
            FormatterConfigSearch::Project(Some(root.path())),
            FormatterConfigSearch::OutsideAncestors,
        ] {
            assert!(
                formatter_candidates(LangId::Nix, &HashMap::new(), search, &path).is_empty(),
                "Nix has no auto-detected formatter"
            );
        }
        for search in [
            FormatterConfigSearch::Project(Some(root.path())),
            FormatterConfigSearch::OutsideAncestors,
        ] {
            let candidates = formatter_candidates(LangId::Nix, &nix, search, &path);
            assert_eq!(candidates.len(), 1, "{candidates:?}");
            assert_eq!(candidates[0].tool, "nixfmt");
            assert!(
                candidates[0].args.is_empty(),
                "nixfmt reads stdin when it is given no file"
            );
        }

        // Cargo.toml makes rustfmt detectable so the test catches a fallback.
        std::fs::write(root.path().join("Cargo.toml"), "[package]\nname = \"t\"\n").unwrap();
        let cross = HashMap::from([("rust".to_string(), "nixfmt".to_string())]);
        assert!(
            formatter_candidates(
                LangId::Rust,
                &cross,
                FormatterConfigSearch::Project(Some(root.path())),
                &root.path().join("lib.rs"),
            )
            .is_empty(),
            "nixfmt must be refused for Rust, without falling back to rustfmt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cached_ruff_version_still_checks_policy_without_running() {
        use crate::edit::tool_launcher::{ToolLauncher, ToolOutcome, ToolRefusal};
        struct RefusingLauncher(std::cell::Cell<usize>);
        impl ToolLauncher for RefusingLauncher {
            fn check(&self, command: &ToolCommand) -> Result<(), ToolRefusal> {
                assert_eq!(command.args, [std::ffi::OsString::from("--version")]);
                self.0.set(self.0.get() + 1);
                Err(ToolRefusal("sandbox_unavailable: refused".into()))
            }

            fn run(&self, _: ToolCommand) -> ToolOutcome {
                panic!("a cached version must not bypass refusal and spawn a probe")
            }
        }
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        crate::executable_cache::write_executable(&bin.join("ruff"), b"#!/bin/sh\nexit 99\n")
            .unwrap();
        assert_eq!(
            ruff_format_availability_with_probe(Some(root.path()), || RuffAvailability::Available),
            RuffAvailability::Available
        );
        let launcher = RefusingLauncher(std::cell::Cell::new(0));
        assert_eq!(
            ruff_format_available(&launcher, Some(root.path())),
            RuffAvailability::Refused
        );
        assert_eq!(launcher.0.get(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn call_keepalive_silent_formatter_supervision_preserves_result_and_timeout() {
        use std::sync::Arc;
        for time_out in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    &format!(
                        "{}; exit 7",
                        crate::test_gate::gate("release", "sleep 0.02")
                    ),
                ])
                .current_dir(dir.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            isolate_in_process_group(&mut command);
            let child = command.spawn().unwrap();
            let clock = Arc::new(AtomicU64::new(0));
            let origin = Instant::now();
            let (tx, pushes) = std::sync::mpsc::channel();
            let token = crate::executor::JobCancellation::new();
            token.set_progress(crate::tool_progress::Progress::with_clock(
                {
                    let clock = clock.clone();
                    move || origin + Duration::from_millis(clock.load(Ordering::SeqCst))
                },
                move |_| tx.send(()).is_ok(),
            ));
            let wait = thread::spawn(move || {
                let _token = crate::executor::install_job_cancellation(token);
                wait_with_deadline(
                    child,
                    "silent-formatter",
                    Instant::now() + Duration::from_secs(if time_out { 2 } else { 15 }),
                    || false,
                )
            });
            for at in (30_000..=270_000).step_by(30_000) {
                clock.store(at, Ordering::SeqCst);
                pushes
                    .recv_timeout(Duration::from_secs(30))
                    .expect("live formatter supervision");
            }
            if !time_out {
                fs::write(dir.path().join("release"), "").unwrap();
            }
            let outcome = wait.join().unwrap();
            if time_out {
                assert!(matches!(outcome, Err(FormatError::Timeout { .. })));
            } else {
                assert_eq!(outcome.unwrap().status.code(), Some(7));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn ruff_availability_does_not_accept_a_probe_after_its_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'ruff 0.1.2\\n'"]);
        assert_eq!(
            ruff_version_command_available(command, Instant::now()),
            RuffAvailability::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn ruff_availability_refuses_overflow_instead_of_parsing_a_prefix() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf 'ruff 0.1.2\\n'; head -c 5000 /dev/zero | tr '\\000' ' '",
        ]);
        assert_eq!(
            ruff_version_command_available(command, Instant::now() + AVAILABILITY_PROBE_BUDGET),
            RuffAvailability::Unknown
        );
    }

    #[test]
    fn ruff_availability_unknown_result_is_not_cached() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let mut calls = 0;

        assert_eq!(
            ruff_format_availability_with_probe(Some(dir.path()), || {
                calls += 1;
                RuffAvailability::Unknown
            }),
            RuffAvailability::Unknown
        );
        assert_eq!(
            ruff_format_availability_with_probe(Some(dir.path()), || {
                calls += 1;
                RuffAvailability::Available
            }),
            RuffAvailability::Available
        );
        assert_eq!(calls, 2, "the unknown probe must be retried");
    }

    #[test]
    fn ruff_availability_completed_negative_result_is_cached() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let mut calls = 0;

        for _ in 0..2 {
            assert_eq!(
                ruff_format_availability_with_probe(Some(dir.path()), || {
                    calls += 1;
                    RuffAvailability::Unavailable
                }),
                RuffAvailability::Unavailable
            );
        }
        assert_eq!(calls, 1, "a completed unavailable result should be cached");
    }

    #[cfg(unix)]
    #[test]
    fn auto_format_ruff_version_check_timeout_has_distinct_skip_reason() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ruff.toml"), "\n").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("ruff");
        crate::executable_cache::write_executable(
            &fake,
            b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exec sleep 10; fi\nexit 0\n",
        )
        .unwrap();

        let path = dir.path().join("main.py");
        fs::write(&path, "print('hello')\n").unwrap();
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            format_on_edit: true,
            ..Config::default()
        };

        let outcome = format_saved(&path, &config);
        assert_eq!(
            outcome,
            FormatOutcome::skipped("formatter_version_check_timeout")
        );
    }

    #[cfg(unix)]
    #[test]
    fn expired_deadline_does_not_join_descendant_held_pipes_after_child_exit() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 1 & exit 0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_in_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        assert!(child.wait().unwrap().success());
        let result = wait_with_deadline(child, "held-pipes", Instant::now(), || false);
        assert!(matches!(result, Err(FormatError::Timeout { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn finite_probe_marks_overflow_instead_of_accepting_a_captured_prefix() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '123\\n'; head -c 5000 /dev/zero"]);
        let output = capture_probe_command(
            command,
            "probe",
            Instant::now() + AVAILABILITY_PROBE_BUDGET,
            || false,
        )
        .unwrap();
        assert!(output.truncated);
        assert!(output.stdout.len() <= PROBE_CAPTURE_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn probe_cancellation_remains_active_after_child_exit() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 1 & exit 0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_in_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        assert!(child.wait().unwrap().success());
        let result = wait_with_deadline(
            child,
            "held-pipes",
            Instant::now() + AVAILABILITY_PROBE_BUDGET,
            || true,
        );
        assert!(matches!(result, Err(FormatError::Timeout { .. })));
    }

    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    #[cfg(unix)]
    fn counting_checker(root: &Path, tool: &str, output: &str, code: i32) {
        let bin = root.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.join(tool);
        crate::executable_cache::write_executable(&path, format!(
            "#!/bin/sh\nprintf 'run\\n' >> '{0}/{tool}-count'\nprintf '%s\\n' \"$@\" >> '{0}/{tool}-args'\nprintf '%s\\n' '{output}'\nexit {code}\n", root.display()
        ).as_bytes()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn truncated_checker_capture_retains_errors_and_marks_validation_incomplete() {
        use crate::edit::tool_launcher::{ToolLauncher, ToolOutcome, ToolRefusal};
        struct LimitedChecker;
        impl ToolLauncher for LimitedChecker {
            fn check(&self, _: &ToolCommand) -> Result<(), ToolRefusal> {
                Ok(())
            }

            fn run(&self, _: ToolCommand) -> ToolOutcome {
                let output = "one.ts(1,1): error TS1000: first diagnostic\n";
                let mut command = Command::new("sh");
                command.args([
                    "-c",
                    &format!("printf '%s' '{output}two.ts(1,1): error TS1001: second diagnostic\n'; exit 1"),
                ]);
                ToolOutcome::from_result(capture_bounded_command(
                    command,
                    "tsc",
                    Instant::now() + Duration::from_secs(5),
                    || false,
                    output.len(),
                    true,
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        counting_checker(dir.path(), "tsc", "", 0);
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            checker: [("typescript".to_string(), "tsc".to_string())].into(),
            ..Config::default()
        };
        let paths = [dir.path().join("one.ts"), dir.path().join("two.ts")];
        let (errors, skipped_reason) = validate_full(&LimitedChecker, &paths[0], &config);
        let batch = validate_full_batch(&LimitedChecker, &paths, &config);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("first diagnostic"));
        assert_eq!(batch.files[0].errors.len(), 1);
        assert!(batch.files[1].errors.is_empty());
        assert_eq!(
            (
                skipped_reason.as_deref(),
                batch.files[0].skipped_reason.as_deref(),
                batch.files[1].skipped_reason.as_deref(),
            ),
            (Some("error"), Some("error"), Some("error"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn batch_validation_groups_distinct_checkers_and_file_arguments() {
        for tool in [
            "tsc",
            "tsgo",
            "cargo",
            "biome",
            "pyright",
            "ruff",
            "go",
            "staticcheck",
        ] {
            let dir = tempfile::tempdir().unwrap();
            // Check the same resolved tool for two languages as well as repeated paths.
            let config = Config {
                project_root: Some(dir.path().to_path_buf()),
                checker: [
                    ("typescript".to_string(), tool.to_string()),
                    ("python".to_string(), "pyright".to_string()),
                ]
                .into(),
                ..Config::default()
            };
            counting_checker(dir.path(), tool, "", 0);
            counting_checker(dir.path(), "pyright", "", 0);
            let paths = ["one.ts", "two.ts", "one.ts", "one.py", "two.py"]
                .map(|path| dir.path().join(path));
            let validation =
                validate_full_batch(&crate::edit::test_launcher::Unconfined, &paths, &config);
            assert_eq!(validation.files.len(), 4);
            assert!(validation
                .files
                .iter()
                .all(|file| file.errors.is_empty() && file.skipped_reason.is_none()));
            for checker in [tool, "pyright"] {
                assert_eq!(
                    fs::read_to_string(dir.path().join(format!("{checker}-count")))
                        .unwrap()
                        .lines()
                        .count(),
                    1,
                    "{tool}/{checker}"
                );
            }
            if matches!(tool, "biome" | "pyright" | "ruff" | "go" | "staticcheck") {
                let args = fs::read_to_string(dir.path().join(format!("{tool}-args"))).unwrap();
                assert_eq!(
                    args.lines().filter(|arg| arg.ends_with("one.ts")).count(),
                    1,
                    "{args}"
                );
                assert_eq!(
                    args.lines().filter(|arg| arg.ends_with("two.ts")).count(),
                    1,
                    "{args}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn batch_validation_preserves_project_roots_and_go_fallback() {
        for tool in ["go", "staticcheck"] {
            for _ in 0..2 {
                let dir = tempfile::tempdir().unwrap();
                counting_checker(dir.path(), tool, "", 0);
                let config = Config {
                    project_root: Some(dir.path().to_path_buf()),
                    checker: [("go".to_string(), tool.to_string())].into(),
                    ..Config::default()
                };
                let paths = ["one/main.go", "two/main.go"].map(|path| dir.path().join(path));
                let validation =
                    validate_full_batch(&crate::edit::test_launcher::Unconfined, &paths, &config);
                assert!(validation
                    .files
                    .iter()
                    .all(|file| file.skipped_reason.is_none()));
                assert_eq!(
                    fs::read_to_string(dir.path().join(format!("{tool}-count")))
                        .unwrap()
                        .lines()
                        .count(),
                    2
                );
                let args = fs::read_to_string(dir.path().join(format!("{tool}-args"))).unwrap();
                assert!(args.contains(paths[0].to_str().unwrap()));
                assert!(args.contains(paths[1].to_str().unwrap()));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn batch_validation_reports_skips_without_claiming_clean_checks() {
        let dir = tempfile::tempdir().unwrap();
        counting_checker(dir.path(), "tsc", "bad configuration", 1);
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            checker: [("typescript".to_string(), "tsc".to_string())].into(),
            ..Config::default()
        };
        let paths = ["one.ts", "two.ts", "notes.txt", "one.py"].map(|path| dir.path().join(path));
        let validation =
            validate_full_batch(&crate::edit::test_launcher::Unconfined, &paths, &config);
        for path in &paths[..2] {
            let mut entry = serde_json::json!({});
            validation.append_to(path, &mut entry);
            assert_eq!(entry["validation_errors"], serde_json::json!([]));
            assert_eq!(entry["validate_skipped_reason"], "error");
        }
        assert!(validation
            .summary()
            .contains("4 files unchecked (error, no_checker_configured, unsupported_language)"));
    }

    #[cfg(unix)]
    #[test]
    fn batch_validation_attributes_root_relative_diagnostics_exactly() {
        let dir = tempfile::tempdir().unwrap();
        counting_checker(
            dir.path(),
            "tsc",
            "one.ts(1,7): error TS2322: number mismatch",
            1,
        );
        let paths = ["one.ts", "nested/one.ts"].map(|path| dir.path().join(path));
        fs::create_dir_all(paths[1].parent().unwrap()).unwrap();
        for path in &paths {
            fs::write(path, "export const n = 1;\n").unwrap();
        }
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            checker: [("typescript".to_string(), "tsc".to_string())].into(),
            ..Config::default()
        };
        let validation =
            validate_full_batch(&crate::edit::test_launcher::Unconfined, &paths, &config);
        assert_eq!(validation.files[0].errors.len(), 1);
        assert_eq!(validation.files[0].errors[0].file, "one.ts");
        assert!(validation.files[1].errors.is_empty());
        assert!(validation.files[1].skipped_reason.is_none());
        assert_eq!(
            validation.summary(),
            "type check: 1 error in 1 of 2 files (tsc)"
        );
    }

    #[test]
    fn batch_validation_summary_pluralizes_errors_and_files() {
        for (files, errors, skipped, expected) in [
            (0, 0, 0, "type check: 0 errors in 0 of 0 files (tsc)"),
            (1, 0, 0, "type check: 0 errors in 0 of 1 file (tsc)"),
            (1, 1, 0, "type check: 1 error in 1 of 1 file (tsc)"),
            (2, 2, 0, "type check: 2 errors in 1 of 2 files (tsc)"),
            (1, 0, 1, "type check: 0 errors in 0 of 1 file (tsc); 1 file unchecked (no_checker_configured)"),
            (2, 0, 2, "type check: 0 errors in 0 of 2 files (tsc); 2 files unchecked (no_checker_configured)"),
        ] {
            let validation = BatchValidation {
                checkers: vec!["tsc".to_string()],
                files: (0..files).map(|index| FileValidation {
                    path: PathBuf::from(format!("{index}.ts")),
                    errors: (0..if index == 0 { errors } else { 0 }).map(|_| ValidationError {
                        file: format!("{index}.ts"), line: 1, column: 1,
                        message: "type mismatch".to_string(), severity: "error".to_string(),
                    }).collect(),
                    skipped_reason: (index < skipped).then(|| "no_checker_configured".to_string()),
                }).collect(),
            };
            assert_eq!(validation.summary(), expected);
        }
    }

    /// Serializes tests that mutate the global TOOL_RESOLUTION_CACHE /
    /// TOOL_AVAILABILITY_CACHE. Cargo runs tests in parallel by default, and
    /// `clear_tool_cache()` from one test would otherwise wipe cached entries
    /// that another test had just written, causing flaky CI failures (the
    /// `resolve_tool_caches_negative_result_until_clear` failure on Linux
    /// runners had exactly this shape).
    fn tool_cache_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let mutex = LOCK.get_or_init(|| Mutex::new(()));
        // Recover from poisoning so a panic in one test doesn't permanently
        // wedge the rest of the suite.
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Format `path` as if AFT had just written its current content.
    pub(super) fn format_saved(path: &Path, config: &Config) -> FormatOutcome {
        let bytes = fs::read(path).unwrap();
        let written = WrittenFile {
            bytes: &bytes,
            lock_held: false,
            language_link: None,
        };
        auto_format(
            &crate::edit::test_launcher::Unconfined,
            path,
            config,
            written,
        )
    }

    /// A tool that exits at once must be noticed when it closes its pipes,
    /// not after a fixed 50 ms sleep.
    #[cfg(unix)]
    #[test]
    fn run_external_tool_wakes_when_the_tool_exits() {
        let before = FULL_POLL_SLEEPS.with(|count| count.get());
        for _ in 0..5 {
            let result = run_external_tool(
                &crate::edit::test_launcher::Unconfined,
                "sh",
                &["-c", "echo done"],
                None,
                30,
            )
            .unwrap();
            assert_eq!(result.stdout.trim(), "done");
        }
        assert_eq!(FULL_POLL_SLEEPS.with(|count| count.get()) - before, 0);
    }

    /// A tool that closes its pipes and keeps running is still waited for.
    #[cfg(unix)]
    #[test]
    fn run_external_tool_waits_for_exit_after_pipes_close() {
        let started = Instant::now();
        let result = run_external_tool(
            &crate::edit::test_launcher::Unconfined,
            "sh",
            &["-c", "exec >&- 2>&-; sleep 0.3; exit 0"],
            None,
            30,
        )
        .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(started.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn run_external_tool_not_found() {
        let result = run_external_tool(
            &crate::edit::test_launcher::Unconfined,
            "__nonexistent_tool_xyz__",
            &[],
            None,
            5,
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            FormatError::NotFound { tool } => {
                assert_eq!(tool, "__nonexistent_tool_xyz__");
            }
            other => panic!("expected NotFound, got: {:?}", other),
        }
    }

    /// Formatters and checkers run on every edit. Their spawn must stay on
    /// std's posix_spawn path: a fork of the multi-GiB daemon on macOS takes
    /// every malloc zone lock. Any `pre_exec` closure in the builder (for
    /// example one that calls `setsid`) silently brings the fork back.
    #[cfg(unix)]
    #[test]
    fn external_tools_spawn_without_fork() {
        let workdir = tempfile::tempdir().unwrap();
        let (result, forks) = crate::effective_path::fork_counter::forks_during(|| {
            run_external_tool(
                &crate::edit::test_launcher::Unconfined,
                "/bin/sh",
                &["-c", "pwd"],
                Some(workdir.path()),
                30,
            )
        });
        let result = result.unwrap();
        let expected = std::fs::canonicalize(workdir.path()).unwrap();
        assert_eq!(
            std::fs::canonicalize(result.stdout.trim()).unwrap(),
            expected,
            "the tool runs in the requested directory"
        );
        assert_eq!(forks, 0, "run_external_tool used fork+exec");

        let (result, forks) = crate::effective_path::fork_counter::forks_during(|| {
            run_external_tool_capture(
                &crate::edit::test_launcher::Unconfined,
                "/bin/sh",
                &["-c", "exit 3"],
                Some(workdir.path()),
                30,
            )
        });
        assert_eq!(result.unwrap().exit_code, 3);
        assert_eq!(forks, 0, "run_external_tool_capture used fork+exec");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn process_state_for_test(pid: u32) -> String {
        let output = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("read process state with ps");
        assert!(
            output.status.success() || output.status.code() == Some(1),
            "ps failed: {output:?}"
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[cfg(target_os = "macos")]
    fn process_state_for_test(pid: u32) -> String {
        if let Some(info) = crate::fs_lock::macos_kinfo(pid) {
            return if info.has_exited() {
                "Z".to_string()
            } else {
                info.state.to_string()
            };
        }
        let pid = libc::pid_t::try_from(pid).expect("pid fits pid_t");
        // A failed kernel query is not proof of exit; only ESRCH confirms absence.
        let absent = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        assert!(
            absent,
            "kern.proc.pid({pid}) did not provide a known process snapshot"
        );
        String::new()
    }

    #[cfg(unix)]
    fn process_is_running_for_test(pid: u32) -> bool {
        // kill(pid, 0) also succeeds for exited processes awaiting reaping.
        // Container PID 1 may leave those zombies around indefinitely.
        let state = process_state_for_test(pid);
        !state.is_empty() && !state.starts_with('Z')
    }

    #[cfg(unix)]
    #[test]
    fn process_is_running_excludes_unreaped_zombies() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut state = process_state_for_test(pid);
        while !state.starts_with('Z') && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            state = process_state_for_test(pid);
        }
        let running = process_is_running_for_test(pid);
        child.wait().unwrap();
        assert!(
            state.starts_with('Z'),
            "expected an unreaped zombie, got {state:?}"
        );
        assert!(!running, "an unreaped zombie is not running");
        assert!(
            !process_is_running_for_test(pid),
            "a reaped child is not running"
        );
    }

    /// The timeout kill reaches the tool's own children through its process
    /// group, so a grandchild cannot keep the output pipes open.
    #[cfg(unix)]
    #[test]
    fn run_external_tool_timeout_kills_grandchildren() {
        let workdir = tempfile::tempdir().unwrap();
        let pid_file = workdir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let result = run_external_tool(
            &crate::edit::test_launcher::Unconfined,
            "/bin/sh",
            &["-c", &script],
            None,
            1,
        );
        assert!(
            matches!(result, Err(FormatError::Timeout { .. })),
            "{result:?}"
        );
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_is_running_for_test(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !process_is_running_for_test(pid),
            "grandchild {pid} survived the timeout kill"
        );
    }

    #[test]
    #[cfg(unix)]
    fn deadline_runner_cancellation_kills_the_process_group() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "exec sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_in_process_group(&mut command);
        let child = command.spawn().unwrap();
        let pid = child.id();
        let result = wait_with_deadline(
            child,
            "cancelled check",
            Instant::now() + Duration::from_secs(30),
            || true,
        );
        assert!(matches!(result, Err(FormatError::Timeout { .. })));
        assert!(!crate::process_identity::is_process_alive(pid));
    }

    #[test]
    fn run_external_tool_timeout_kills_subprocess() {
        // Use a native long-running command on each platform so the test reaches the
        // timeout mechanism instead of depending on Unix utilities being on Windows PATH.
        let (tool, args): (&str, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "60", "127.0.0.1"])
        } else {
            ("sleep", &["60"])
        };
        let result =
            run_external_tool(&crate::edit::test_launcher::Unconfined, tool, args, None, 1);
        assert!(result.is_err());
        match result.unwrap_err() {
            FormatError::Timeout { tool, timeout_secs } => {
                assert_eq!(tool, if cfg!(windows) { "ping" } else { "sleep" });
                assert_eq!(timeout_secs, 1);
            }
            other => panic!("expected Timeout, got: {:?}", other),
        }
    }

    #[test]
    fn run_external_tool_success() {
        // `echo` is a cmd builtin rather than an executable on Windows.
        let (tool, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "echo hello"])
        } else {
            ("echo", &["hello"])
        };
        let result =
            run_external_tool(&crate::edit::test_launcher::Unconfined, tool, args, None, 5);
        assert!(result.is_ok());
        let res = result.unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(res.stdout.contains("hello"));
    }

    #[cfg(windows)]
    #[test]
    fn run_external_tool_invokes_npm_style_batch_shim() {
        let temp = tempfile::tempdir().unwrap();
        let shim = temp.path().join("formatter shim.cmd");
        std::fs::write(&shim, "@echo off\r\necho %~1\r\n").unwrap();

        let result = run_external_tool(
            &crate::edit::test_launcher::Unconfined,
            shim.to_str().unwrap(),
            &["--stdin-filepath"],
            None,
            5,
        )
        .unwrap();

        assert_eq!(result.stdout.trim(), "--stdin-filepath");
    }

    #[cfg(unix)]
    #[test]
    fn format_helper_handles_large_stderr_without_deadlock() {
        let start = Instant::now();
        let result = run_external_tool_capture(
            &crate::edit::test_launcher::Unconfined,
            "sh",
            &[
                "-c",
                "i=0; while [ $i -lt 1024 ]; do printf '%1024s\\n' x >&2; i=$((i+1)); done",
            ],
            None,
            2,
        )
        .expect("large stderr command should complete");

        assert_eq!(result.exit_code, 0);
        assert!(
            result.stderr.len() >= 1024 * 1024,
            "expected full stderr capture, got {} bytes",
            result.stderr.len()
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn run_external_tool_nonzero_exit() {
        // Use cmd's explicit exit on Windows because the Unix `false` utility is absent.
        let (tool, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "exit /b 1"])
        } else {
            ("false", &[])
        };
        let result =
            run_external_tool(&crate::edit::test_launcher::Unconfined, tool, args, None, 5);
        assert!(result.is_err());
        match result.unwrap_err() {
            FormatError::Failed { tool, .. } => {
                assert_eq!(tool, if cfg!(windows) { "cmd" } else { "false" });
            }
            other => panic!("expected Failed, got: {:?}", other),
        }
    }

    #[test]
    fn auto_format_unsupported_language() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        fs::write(&path, "hello").unwrap();

        // format_on_edit defaults to false; opt in so we reach the
        // language-detection path this test asserts.
        let config = Config {
            format_on_edit: true,
            ..Config::default()
        };
        assert_eq!(
            format_saved(&path, &config),
            FormatOutcome::skipped("unsupported_language")
        );
    }

    #[test]
    fn outside_formatter_ancestor_walk_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let parent = (0..65).fold(dir.path().to_path_buf(), |dir, _| dir.join("d"));
        std::fs::create_dir_all(&parent).unwrap();
        let file = parent.join("main.rs");
        let directories = outside_formatter_config_dirs(&file, None);
        assert_eq!(directories.len(), 64);
        assert_eq!(directories[0], parent);
        assert!(!directories.contains(&dir.path()));
    }

    #[test]
    fn outside_formatter_rustfmt_keeps_edition_lookup_inside_git_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace.package]\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nedition.workspace = true\n",
        )
        .unwrap();
        let file = repo.join("src/main.rs");
        let args = |search| {
            formatter_candidates(LangId::Rust, &HashMap::new(), search, &file)
                .remove(0)
                .args
        };

        assert!(args(FormatterConfigSearch::OutsideAncestors).is_empty());
        assert_eq!(
            args(FormatterConfigSearch::Project(Some(&repo))),
            ["--edition".to_string(), "2024".to_string()],
        );
    }

    #[test]
    fn detect_formatter_rust_when_rustfmt_available() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        let path = dir.path().join("test.rs");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let result = detect_formatter(&path, LangId::Rust, &config);
        if resolve_tool("rustfmt", config.project_root.as_deref()).is_some() {
            let (cmd, args) = result.unwrap();
            // Windows resolves to `rustfmt.exe` and may include a full path
            // (e.g. `C:\Users\...\.cargo\bin\rustfmt.exe`). Just require the
            // command stem to be `rustfmt`.
            let stem = std::path::Path::new(&cmd)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            assert_eq!(stem, "rustfmt", "expected rustfmt, got {cmd}");
            assert!(args.is_empty(), "rustfmt reads stdin: {args:?}");
        } else {
            assert!(result.is_none());
        }
    }

    #[test]
    fn detect_formatter_go_mapping() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("go.mod"), "module test\ngo 1.21").unwrap();
        let path = dir.path().join("main.go");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let result = detect_formatter(&path, LangId::Go, &config);
        if resolve_tool("goimports", config.project_root.as_deref()).is_some() {
            let (cmd, args) = result.unwrap();
            assert_eq!(
                std::path::Path::new(&cmd)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
                "goimports",
                "expected goimports, got {cmd}"
            );
            assert_eq!(args[0], "-srcdir");
        } else if resolve_tool("gofmt", config.project_root.as_deref()).is_some() {
            let (cmd, args) = result.unwrap();
            assert_eq!(
                std::path::Path::new(&cmd)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
                "gofmt",
                "expected gofmt, got {cmd}"
            );
            assert!(args.is_empty(), "gofmt reads stdin: {args:?}");
        } else {
            assert!(result.is_none());
        }
    }

    #[test]
    fn detect_formatter_python_mapping() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ruff.toml"), "").unwrap();
        let path = dir.path().join("main.py");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let result = detect_formatter(&path, LangId::Python, &config);
        if resolve_tool("ruff", config.project_root.as_deref()).is_some() {
            let (cmd, args) = result.unwrap();
            assert_eq!(
                std::path::Path::new(&cmd)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
                "ruff",
                "expected ruff, got {cmd}"
            );
            assert!(args.contains(&"format".to_string()));
        } else {
            assert!(result.is_none());
        }
    }

    #[test]
    fn detect_formatter_no_config_returns_none() {
        let path = Path::new("test.ts");
        let result = detect_formatter(path, LangId::TypeScript, &Config::default());
        assert!(
            result.is_none(),
            "expected no formatter without project config"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detect_formatter_oxfmt_config_for_typescript_projects() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".oxfmtrc.json"), "{}\n").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("oxfmt");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho 1.0.0").unwrap();

        let path = dir.path().join("src/app.ts");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };

        let (cmd, args) = detect_formatter(&path, LangId::TypeScript, &config).unwrap();
        assert!(cmd.ends_with("oxfmt"), "expected oxfmt, got {cmd}");
        assert_eq!(args[0], "--stdin-filepath");
        assert!(args.iter().any(|arg| arg.ends_with("src/app.ts")));
    }

    // Unix-only: `resolve_tool_uncached` checks `node_modules/.bin/<name>`
    // without trying Windows extensions (.cmd/.exe/.bat). Writing
    // `biome.cmd` would not be found by the resolver. A future product
    // fix could extend resolve_tool to honor PATHEXT; for now this test
    // focuses on the explicit-override semantics on Unix.
    #[cfg(unix)]
    #[test]
    fn detect_formatter_explicit_override() {
        // Create a temp dir with a fake node_modules/.bin/biome so resolve_tool finds it
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("biome");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho 1.0.0").unwrap();

        let path = Path::new("test.ts");
        let mut config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        config
            .formatter
            .insert("typescript".to_string(), "biome".to_string());
        let result = detect_formatter(path, LangId::TypeScript, &config);
        let (cmd, args) = result.unwrap();
        assert!(cmd.contains("biome"), "expected biome in cmd, got: {}", cmd);
        assert!(args.contains(&"format".to_string()));
        assert!(args.contains(&"--stdin-file-path=test.ts".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn detect_formatter_explicit_oxfmt_override() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("oxfmt");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho 1.0.0").unwrap();

        let path = Path::new("test.ts");
        let mut config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        config
            .formatter
            .insert("typescript".to_string(), "oxfmt".to_string());

        let (cmd, args) = detect_formatter(path, LangId::TypeScript, &config).unwrap();
        assert!(cmd.contains("oxfmt"), "expected oxfmt in cmd, got: {cmd}");
        assert_eq!(
            args,
            vec!["--stdin-filepath".to_string(), "test.ts".to_string()]
        );
    }

    #[test]
    fn resolve_tool_caches_positive_result_until_clear() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let tool = bin_dir.join("aft-cache-hit-tool");
        fs::write(&tool, "#!/bin/sh\necho cached").unwrap();

        let first = resolve_tool("aft-cache-hit-tool", Some(dir.path()));
        assert_eq!(first.as_deref(), Some(tool.to_string_lossy().as_ref()));

        fs::remove_file(&tool).unwrap();
        let cached = resolve_tool("aft-cache-hit-tool", Some(dir.path()));
        assert_eq!(cached, first);

        clear_tool_cache();
        assert!(resolve_tool("aft-cache-hit-tool", Some(dir.path())).is_none());
    }

    #[test]
    fn resolve_tool_caches_negative_result_until_clear() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        let tool = bin_dir.join("aft-cache-miss-tool");

        assert!(resolve_tool("aft-cache-miss-tool", Some(dir.path())).is_none());

        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(&tool, "#!/bin/sh\necho cached").unwrap();
        assert!(resolve_tool("aft-cache-miss-tool", Some(dir.path())).is_none());

        clear_tool_cache();
        assert_eq!(
            resolve_tool("aft-cache-miss-tool", Some(dir.path())).as_deref(),
            Some(tool.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn auto_format_happy_path_rustfmt() {
        if resolve_tool("rustfmt", None).is_none() {
            crate::slog_warn!("skipping: rustfmt not available");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        let path = dir.path().join("test.rs");

        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "fn    main()   {{  println!(\"hello\");  }}").unwrap();
        drop(f);

        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            format_on_edit: true,
            // This checks the happy path, not the timeout: a loaded Windows
            // runner has taken more than the 10 s default to start rustfmt
            // through the rustup shim.
            formatter_timeout_secs: 120,
            ..Config::default()
        };
        let FormatOutcome {
            formatted,
            skipped_reason: reason,
            ..
        } = format_saved(&path, &config);
        // Name the skip reason on failure: this has failed on loaded Windows
        // runners with no way to tell a rustfmt timeout from a resolve miss.
        assert!(
            formatted,
            "expected formatting to succeed (reason: {reason:?})"
        );
        assert!(reason.is_none(), "unexpected skip reason: {reason:?}");

        let content = fs::read_to_string(&path).unwrap();
        assert!(
            !content.contains("fn    main"),
            "expected rustfmt to fix spacing"
        );
    }

    /// npm installs formatters on Windows as `.cmd` files, which must pass
    /// their stdin on to the formatter.
    #[cfg(windows)]
    #[test]
    fn a_batch_shim_formats_text_from_stdin() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("prettier.cmd"),
            "@echo off\r\nfindstr \"const\"\r\n",
        )
        .unwrap();
        let path = dir.path().join("a.ts");
        fs::write(&path, "\n\nconst a = 1;\n").unwrap();
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            format_on_edit: true,
            formatter_timeout_secs: 120,
            formatter: [("typescript".to_string(), "prettier".to_string())].into(),
            ..Config::default()
        };
        let outcome = format_saved(&path, &config);
        assert!(outcome.formatted, "{outcome:?}");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), ["const a = 1;"]);
    }

    #[test]
    fn formatter_excluded_path_detects_biome_messages() {
        // Real biome 1.x output when invoked on a path outside files.includes.
        let stderr = "format ━━━━━━━━━━━━━━━━━\n\n  × No files were processed in the specified paths.\n\n  i Check your biome.json or biome.jsonc to ensure the paths are not ignored by the configuration.\n";
        assert!(
            formatter_excluded_path(stderr),
            "expected biome exclusion stderr to be detected"
        );
    }

    #[test]
    fn formatter_excluded_path_detects_prettier_messages() {
        // Real prettier output when given a glob/path that resolves to nothing
        // it's allowed to format (after .prettierignore filtering).
        let stderr = "[error] No files matching the pattern were found: \"src/scratch.ts\".\n";
        assert!(
            formatter_excluded_path(stderr),
            "expected prettier exclusion stderr to be detected"
        );
    }

    #[test]
    fn formatter_excluded_path_detects_oxfmt_messages() {
        assert!(formatter_excluded_path(
            "Expected at least one target file. All matched files may have been excluded by ignore rules."
        ));
        assert!(formatter_excluded_path(
            "No files found matching the given patterns."
        ));
    }

    #[test]
    fn formatter_excluded_path_detects_stdin_messages() {
        // Real biome output on stdin: 2.6 and 1.9.
        assert!(formatter_excluded_path(
            "The content was not formatted because the path `/p/src/a.ts` is ignored."
        ));
        assert!(formatter_excluded_path(
            "The content was not formatted because the formatter is currently disabled."
        ));
        // Real black output for a path under `force-exclude`.
        assert!(formatter_excluded_path(
            "No Python files are present to be formatted. Nothing to do 😴"
        ));
    }

    #[test]
    fn formatter_excluded_path_detects_ruff_messages() {
        // Real ruff output when invoked outside its [tool.ruff] scope.
        let stderr = "warning: No Python files found under the given path(s).\n";
        assert!(
            formatter_excluded_path(stderr),
            "expected ruff exclusion stderr to be detected"
        );
    }

    #[test]
    fn formatter_excluded_path_is_case_insensitive() {
        assert!(formatter_excluded_path("NO FILES WERE PROCESSED"));
        assert!(formatter_excluded_path("Ignored By The Configuration"));
        assert!(formatter_excluded_path("EXPECTED AT LEAST ONE TARGET FILE"));
    }

    #[test]
    fn formatter_excluded_path_rejects_real_errors() {
        // Counter-cases: actual formatter errors must NOT be treated as
        // exclusion. This guards against the detection being too greedy.
        assert!(!formatter_excluded_path(""));
        assert!(!formatter_excluded_path("syntax error: unexpected token"));
        assert!(!formatter_excluded_path("formatter crashed: out of memory"));
        assert!(!formatter_excluded_path(
            "permission denied: /readonly/file"
        ));
        assert!(!formatter_excluded_path(
            "biome internal error: please report"
        ));
    }

    #[test]
    fn parse_tsc_output_basic() {
        let stdout = "src/app.ts(10,5): error TS2322: Type 'string' is not assignable to type 'number'.\nsrc/app.ts(20,1): error TS2304: Cannot find name 'foo'.\n";
        let file = Path::new("src/app.ts");
        let errors = parse_tsc_output(stdout, "", file);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].line, 10);
        assert_eq!(errors[0].column, 5);
        assert_eq!(errors[0].severity, "error");
        assert!(errors[0].message.contains("TS2322"));
        assert_eq!(errors[1].line, 20);
    }

    #[test]
    fn parse_tsc_output_filters_other_files() {
        let stdout =
            "other.ts(1,1): error TS2322: wrong file\nsrc/app.ts(5,3): error TS1234: our file\n";
        let file = Path::new("src/app.ts");
        let errors = parse_tsc_output(stdout, "", file);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 5);
    }

    #[test]
    fn parse_cargo_output_basic() {
        let json_line = r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","spans":[{"file_name":"src/main.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
        let file = Path::new("src/main.rs");
        let errors = parse_cargo_output(json_line, "", file);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 10);
        assert_eq!(errors[0].column, 5);
        assert_eq!(errors[0].severity, "error");
        assert!(errors[0].message.contains("mismatched types"));
    }

    #[test]
    fn parse_cargo_output_skips_notes() {
        // Notes and help messages should be filtered out
        let json_line = r#"{"reason":"compiler-message","message":{"level":"note","message":"expected this","spans":[{"file_name":"src/main.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
        let file = Path::new("src/main.rs");
        let errors = parse_cargo_output(json_line, "", file);
        assert_eq!(errors.len(), 0);
    }

    #[test]
    fn parse_cargo_output_filters_other_files() {
        let json_line = r#"{"reason":"compiler-message","message":{"level":"error","message":"err","spans":[{"file_name":"src/other.rs","line_start":1,"column_start":1,"is_primary":true}]}}"#;
        let file = Path::new("src/main.rs");
        let errors = parse_cargo_output(json_line, "", file);
        assert_eq!(errors.len(), 0);
    }

    #[test]
    fn parse_go_vet_output_basic() {
        let stderr = "main.go:10:5: unreachable code\nmain.go:20: another issue\n";
        let file = Path::new("main.go");
        let errors = parse_go_vet_output(stderr, file);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].line, 10);
        assert_eq!(errors[0].column, 5);
        assert!(errors[0].message.contains("unreachable code"));
        assert_eq!(errors[1].line, 20);
        assert_eq!(errors[1].column, 0);
    }

    #[test]
    fn parse_pyright_output_basic() {
        let stdout = r#"{"generalDiagnostics":[{"file":"test.py","range":{"start":{"line":4,"character":10}},"message":"Type error here","severity":"error"}]}"#;
        let file = Path::new("test.py");
        let errors = parse_pyright_output(stdout, file);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 5); // 0-indexed → 1-indexed
        assert_eq!(errors[0].column, 11);
        assert_eq!(errors[0].severity, "error");
        assert!(errors[0].message.contains("Type error here"));
    }

    #[test]
    fn validate_full_unsupported_language() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        fs::write(&path, "hello").unwrap();

        let config = Config::default();
        let (errors, reason) =
            validate_full(&crate::edit::test_launcher::Unconfined, &path, &config);
        assert!(errors.is_empty());
        assert_eq!(reason.as_deref(), Some("unsupported_language"));
    }

    #[test]
    fn python_candidates_use_pyproject_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.py");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        for (source, formatter, checker) in [
            ("[tool.ruff.lint]\n", Some("ruff"), Some("ruff")),
            ("[tool.ruff.format]\n", Some("ruff"), Some("ruff")),
            ("# [tool.ruff]\n# [tool.black]\n", None, None),
            ("[tool.ruff]\n", Some("ruff"), Some("ruff")),
            ("[tool.black]\n", Some("black"), None),
        ] {
            fs::write(dir.path().join("pyproject.toml"), source).unwrap();
            let formatters =
                detected_formatter_candidates(LangId::Python, Some(dir.path()), &path, Vec::new);
            let checkers = checker_candidates(LangId::Python, &config, path.to_str().unwrap());
            assert_eq!(
                formatters.len(),
                usize::from(formatter.is_some()),
                "{source}"
            );
            assert_eq!(checkers.len(), usize::from(checker.is_some()), "{source}");
            assert_eq!(
                formatters.first().map(|c| c.tool.as_str()),
                formatter,
                "{source}"
            );
            assert_eq!(
                checkers.first().map(|c| c.tool.as_str()),
                checker,
                "{source}"
            );
        }
    }

    #[test]
    fn detect_type_checker_rust() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        let path = dir.path().join("src/main.rs");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let result = detect_type_checker(&path, LangId::Rust, &config);
        if resolve_tool("cargo", config.project_root.as_deref()).is_some() {
            let (cmd, args) = result.unwrap();
            assert_eq!(
                std::path::Path::new(&cmd)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
                "cargo",
                "expected cargo, got {cmd}"
            );
            assert!(args.contains(&"check".to_string()));
        } else {
            assert!(result.is_none());
        }
    }

    #[test]
    fn detect_type_checker_go() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("go.mod"), "module test\ngo 1.21").unwrap();
        let path = dir.path().join("main.go");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let result = detect_type_checker(&path, LangId::Go, &config);
        if resolve_tool("go", config.project_root.as_deref()).is_some() {
            let (cmd, _args) = result.unwrap();
            // Resolved paths may be absolute after PATH / well-known lookup.
            let name = checker_executable_name(&cmd);
            assert!(
                name == "go" || name == "staticcheck",
                "expected go or staticcheck, got {cmd}"
            );
        } else {
            assert!(result.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_defaults_to_tsc_for_typescript() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_tsc = bin_dir.join("tsc");
        crate::executable_cache::write_executable(&fake_tsc, b"#!/bin/sh\nexit 0").unwrap();
        let fake_tsgo = bin_dir.join("tsgo");
        crate::executable_cache::write_executable(&fake_tsgo, b"#!/bin/sh\nexit 0").unwrap();

        let path = dir.path().join("src/app.ts");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };

        let (cmd, args) = detect_type_checker(&path, LangId::TypeScript, &config).unwrap();
        assert!(cmd.ends_with("tsc"), "expected tsc by default, got: {cmd}");
        assert_eq!(args, vec!["--noEmit", "--pretty", "false"]);
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_uses_tsgo_when_explicitly_configured() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_tsgo = bin_dir.join("tsgo");
        crate::executable_cache::write_executable(&fake_tsgo, b"#!/bin/sh\nexit 0").unwrap();

        let path = dir.path().join("src/app.ts");
        let mut config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        config
            .checker
            .insert("typescript".to_string(), "tsgo".to_string());

        let (cmd, args) = detect_type_checker(&path, LangId::TypeScript, &config).unwrap();
        assert!(cmd.ends_with("tsgo"), "expected tsgo, got: {cmd}");
        assert_eq!(args, vec!["--noEmit", "--pretty", "false"]);
    }

    #[cfg(unix)]
    #[test]
    fn validate_full_explicit_tsgo_parses_diagnostics() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let path = src_dir.join("app.ts");
        fs::write(&path, "const value: number = 'nope';\n").unwrap();

        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_tsgo = bin_dir.join("tsgo");
        crate::executable_cache::write_executable(
            &fake_tsgo,
            b"#!/bin/sh\nif [ \"$1 $2 $3\" != \"--noEmit --pretty false\" ]; then echo \"bad args: $*\" >&2; exit 3; fi\nprintf '%s\n' \"src/app.ts(1,23): error TS2322: Type 'string' is not assignable to type 'number'.\"\nexit 2\n",
        )
        .unwrap();
        // Pay the macOS first-exec assessment for the fresh shim in setup:
        // under a busy syspolicyd it can exceed the checker timeout inside
        // validate_full and fail this test as a spurious "timeout" skip.
        let _ = std::process::Command::new(&fake_tsgo)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        let mut config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        config
            .checker
            .insert("typescript".to_string(), "tsgo".to_string());

        let (errors, reason) =
            validate_full(&crate::edit::test_launcher::Unconfined, &path, &config);
        assert_eq!(reason, None);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 1);
        assert_eq!(errors[0].column, 23);
        assert!(errors[0].message.contains("TS2322"));
    }

    #[test]
    fn run_external_tool_capture_nonzero_not_error() {
        // Use a native non-zero command on each platform so this remains a capture test.
        let (tool, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "exit /b 1"])
        } else {
            ("false", &[])
        };
        let result =
            run_external_tool_capture(&crate::edit::test_launcher::Unconfined, tool, args, None, 5);
        assert!(result.is_ok(), "capture should not error on non-zero exit");
        assert_eq!(result.unwrap().exit_code, 1);
    }

    #[cfg(unix)]
    #[test]
    fn run_external_tool_capture_preserves_lossy_utf8() {
        let outcome = run_external_tool_capture(
            &crate::edit::test_launcher::Unconfined,
            "/bin/sh",
            &["-c", r#"printf '{"VALUE":"\377"}'"#],
            None,
            2,
        )
        .unwrap();
        assert_eq!(outcome.stdout, "{\"VALUE\":\"�\"}");
        assert_eq!(outcome.exit_code, 0);
        assert!(!outcome.truncated);
    }

    #[test]
    fn run_external_tool_capture_not_found() {
        let result = run_external_tool_capture(
            &crate::edit::test_launcher::Unconfined,
            "__nonexistent_xyz__",
            &[],
            None,
            5,
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            FormatError::NotFound { tool } => assert_eq!(tool, "__nonexistent_xyz__"),
            other => panic!("expected NotFound, got: {:?}", other),
        }
    }

    // GitHub issue #47: GUI-launched editors miss /opt/homebrew/bin etc. from
    // PATH. `try_well_known_path_lookup` should find the tool at well-known
    // install locations even when PATH wouldn't.
    #[cfg(unix)]
    #[test]
    fn well_known_search_paths_include_homebrew_cargo_go_and_local() {
        let home = std::ffi::OsString::from("/Users/test-home");
        let paths = well_known_search_paths("toolx", Some(&home));
        let strs: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        // Order matters: Homebrew prefixes come first so an installed-via-brew
        // tool wins over a HOME-rooted shim.
        assert_eq!(strs[0], "/opt/homebrew/bin/toolx");
        assert_eq!(strs[1], "/usr/local/bin/toolx");
        assert_eq!(strs[2], "/usr/local/go/bin/toolx");
        assert_eq!(strs[3], "/usr/bin/toolx");
        assert_eq!(strs[4], "/snap/bin/toolx");
        assert_eq!(strs[5], "/Users/test-home/.cargo/bin/toolx");
        assert_eq!(strs[6], "/Users/test-home/go/bin/toolx");
        assert_eq!(strs[7], "/Users/test-home/.local/bin/toolx");
        assert_eq!(strs.len(), 8);
    }

    #[cfg(unix)]
    #[test]
    fn well_known_search_paths_skips_home_when_unset() {
        let paths = well_known_search_paths("toolx", None);
        assert_eq!(paths.len(), 5);
        assert!(paths[0].ends_with("opt/homebrew/bin/toolx"));
        assert!(paths[1].ends_with("usr/local/bin/toolx"));
        assert!(paths[2].ends_with("usr/local/go/bin/toolx"));
        assert!(paths[3].ends_with("usr/bin/toolx"));
        assert!(paths[4].ends_with("snap/bin/toolx"));
    }

    #[cfg(unix)]
    #[test]
    fn try_well_known_path_lookup_in_finds_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let tool_path = bin_dir.join("toolx");
        crate::executable_cache::write_executable(&tool_path, b"#!/bin/sh\necho test").unwrap();

        let candidates = vec![
            dir.path().join("missing/toolx"),
            tool_path.clone(),
            dir.path().join("alt/toolx"),
        ];
        let found = try_well_known_path_lookup_in(&candidates);
        assert_eq!(found, Some(tool_path));
    }

    #[cfg(unix)]
    #[test]
    fn try_well_known_path_lookup_in_skips_non_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        // File exists but is not marked executable (default 0o644 on most umasks).
        let tool_path = bin_dir.join("toolx");
        fs::write(&tool_path, "not a real tool").unwrap();

        let found = try_well_known_path_lookup_in(&std::slice::from_ref(&tool_path));
        assert!(found.is_none(), "non-executable file should be skipped");
    }

    #[cfg(unix)]
    #[test]
    fn try_well_known_path_lookup_in_skips_directories_and_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the expected path should not count as a tool.
        let candidates = vec![dir.path().to_path_buf(), dir.path().join("does-not-exist")];
        assert!(try_well_known_path_lookup_in(&candidates).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn try_well_known_path_lookup_finds_npm_global_shim() {
        let dir = tempfile::tempdir().unwrap();
        let npm_bin = dir.path().join("npm");
        fs::create_dir_all(&npm_bin).unwrap();
        let shim = npm_bin.join("biome.cmd");
        fs::write(&shim, "@echo off\n").unwrap();

        let saved_disable = std::env::var_os("AFT_DISABLE_WELL_KNOWN_LOOKUP");
        std::env::remove_var("AFT_DISABLE_WELL_KNOWN_LOOKUP");
        let saved_appdata = std::env::var_os("APPDATA");
        std::env::set_var("APPDATA", dir.path());

        let found = try_well_known_path_lookup("biome");

        if let Some(value) = saved_appdata {
            std::env::set_var("APPDATA", value);
        } else {
            std::env::remove_var("APPDATA");
        }
        if let Some(value) = saved_disable {
            std::env::set_var("AFT_DISABLE_WELL_KNOWN_LOOKUP", value);
        }

        assert_eq!(found.as_deref(), Some(shim.as_path()));
    }

    // GitHub issue #47: wording must not claim "but not installed" — the tool
    // may be installed but missing from AFT's PATH (GUI-launched editor).
    #[test]
    fn configured_tool_hint_does_not_claim_not_installed() {
        let hint = configured_tool_hint("biome", "biome.json");
        assert!(
            hint.contains("was not found on PATH or in common install locations"),
            "hint should explain the PATH miss: got {:?}",
            hint
        );
        assert!(
            !hint.contains("but not installed"),
            "hint must not claim the tool isn't installed: got {:?}",
            hint
        );
    }

    #[test]
    fn install_hint_for_go_mentions_path() {
        // Verify the Go-specific hint nudges users toward checking PATH
        // (Homebrew install location is the most common GUI-launch PATH miss).
        let hint = install_hint("go");
        assert!(
            hint.contains("PATH"),
            "go install hint should mention PATH: got {:?}",
            hint
        );
    }

    #[test]
    fn read_bounded_to_string_truncates_after_limit() {
        let (text, truncated) = read_bounded_to_string(std::io::Cursor::new(b"abcdef"), 4);
        assert_eq!(text, "abcd");
        assert!(truncated);

        let (text, truncated) = read_bounded_to_string(std::io::Cursor::new(b"abc"), 4);
        assert_eq!(text, "abc");
        assert!(!truncated);
    }

    #[test]
    fn windows_local_node_bin_extensions_follow_pathext_then_defaults() {
        let pathext = std::ffi::OsString::from(".EXE;.CMD;.BAT;.CMD");
        let extensions = windows_local_node_bin_extensions(Some(&pathext));
        assert_eq!(extensions, vec![".exe", ".cmd", ".bat", ".ps1"]);
    }

    #[test]
    fn checker_executable_name_strips_paths_and_windows_extensions() {
        assert_eq!(checker_executable_name("/usr/local/bin/ruff"), "ruff");
        assert_eq!(checker_executable_name(r"C:\Go\bin\go.exe"), "go");
        assert_eq!(
            checker_executable_name(r"C:\repo\node_modules\.bin\biome.cmd"),
            "biome"
        );
    }

    #[test]
    fn parse_biome_output_json_reporter() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/app.ts");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "const value = 1;\nconsole.log(value);\n").unwrap();
        // Build the JSON via serde so the path is correctly escaped on Windows
        // (backslashes in paths would otherwise break a raw JSON string literal).
        let stdout = serde_json::json!({
            "diagnostics": [
                {
                    "severity": "warning",
                    "description": "Avoid console.log",
                    "location": {
                        "path": { "file": file.to_string_lossy() },
                        "span": [17, 28],
                    },
                },
            ],
        })
        .to_string();

        let errors = parse_biome_output(&stdout, "", &file);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 2);
        assert_eq!(errors[0].column, 1);
        assert_eq!(errors[0].severity, "warning");
        assert!(errors[0].message.contains("Avoid console.log"));
    }

    #[test]
    fn parse_ruff_output_json() {
        let stdout = r#"[{"filename":"pkg/main.py","location":{"row":3,"column":5},"code":"F401","message":"`os` imported but unused"}]"#;
        let errors = parse_ruff_output(stdout, "", Path::new("pkg/main.py"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 3);
        assert_eq!(errors[0].column, 5);
        assert!(errors[0].message.contains("F401"));
    }

    #[test]
    fn parse_staticcheck_output_json_lines() {
        let stdout = r#"{"code":"SA4006","severity":"error","location":{"file":"C:\\repo\\main.go","line":10,"column":5},"message":"value is never used"}"#;
        let errors = parse_staticcheck_output(stdout, "", Path::new(r"C:\repo\main.go"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 10);
        assert_eq!(errors[0].column, 5);
        assert!(errors[0].message.contains("SA4006"));
    }

    #[test]
    fn parse_go_vet_output_handles_windows_drive_letters() {
        let stderr = r"C:\repo\main.go:10:5: unreachable code
C:\repo\other.go:1:1: other file
";
        let errors = parse_go_vet_output(stderr, Path::new(r"C:\repo\main.go"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 10);
        assert_eq!(errors[0].column, 5);
        assert_eq!(errors[0].message, "unreachable code");
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_biome_uses_json_reporter() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("biome.json"), "{}\n").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("biome");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho 1.0.0\n").unwrap();

        let path = dir.path().join("src/app.ts");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };

        let (cmd, args) = detect_type_checker(&path, LangId::TypeScript, &config).unwrap();
        assert!(cmd.ends_with("biome"), "expected biome, got: {cmd}");
        assert_eq!(args[0], "check");
        assert!(args.contains(&"--reporter=json".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_ruff_does_not_require_formatter_version() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ruff.toml"), "\n").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("ruff");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho 'ruff 0.0.1'\n")
            .unwrap();

        let path = dir.path().join("main.py");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };

        assert_eq!(
            ruff_format_available(
                &crate::edit::test_launcher::Unconfined,
                config.project_root.as_deref()
            ),
            RuffAvailability::Unavailable
        );
        let (cmd, args) = detect_type_checker(&path, LangId::Python, &config).unwrap();
        assert!(cmd.ends_with("ruff"), "expected ruff checker, got: {cmd}");
        assert_eq!(args[0], "check");
        assert!(args.contains(&"--output-format=json".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_staticcheck_uses_json_reporter() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("go.mod"), "module test\ngo 1.21\n").unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake = bin_dir.join("staticcheck");
        crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho staticcheck\n").unwrap();

        let path = dir.path().join("main.go");
        let config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };

        let (cmd, args) = detect_type_checker(&path, LangId::Go, &config).unwrap();
        assert!(
            cmd.ends_with("staticcheck"),
            "expected staticcheck, got: {cmd}"
        );
        assert_eq!(args[0], "-f");
        assert_eq!(args[1], "json");
    }

    #[cfg(unix)]
    #[test]
    fn detect_type_checker_uses_resolved_cargo_and_go_paths() {
        let _guard = tool_cache_test_lock();
        clear_tool_cache();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin_dir).unwrap();
        for name in ["cargo", "go"] {
            let fake = bin_dir.join(name);
            crate::executable_cache::write_executable(&fake, b"#!/bin/sh\necho fake\n").unwrap();
        }

        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"test\"\n",
        )
        .unwrap();
        let rust_config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let (cargo_cmd, _) =
            detect_type_checker(&dir.path().join("src/main.rs"), LangId::Rust, &rust_config)
                .unwrap();
        assert_eq!(cargo_cmd, bin_dir.join("cargo").to_string_lossy());

        fs::remove_file(dir.path().join("Cargo.toml")).unwrap();
        fs::write(dir.path().join("go.mod"), "module test\ngo 1.21\n").unwrap();
        let mut go_config = Config {
            project_root: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        go_config.checker.insert("go".to_string(), "go".to_string());
        let (go_cmd, _) =
            detect_type_checker(&dir.path().join("main.go"), LangId::Go, &go_config).unwrap();
        assert_eq!(go_cmd, bin_dir.join("go").to_string_lossy());
    }
}

#[cfg(test)]
mod audit_regressions {
    #[test]
    fn tail_utf8_boundary() {
        let text = format!("é{}", "x".repeat(499));
        assert_eq!(super::short_output_tail(&text).unwrap(), format!("…{text}"));
    }
}
