//! AFT-owned environment and files for first-party agent children.
//!
//! The governance controls in this module are attached to spawned bash and PTY
//! children. AFT never edits the user's shell startup files or global Git
//! configuration, so an operator's terminal keeps its existing behavior.

use crate::process_spawn::CommandExt as _;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;

#[cfg(unix)]
pub(crate) mod cargo_git_fetch;
mod git_hook_version;
pub(crate) mod gradle_home;
#[cfg(target_os = "macos")]
pub(crate) mod guarded_search;
pub(crate) use gradle_home::launcher_environment;
mod launch_names;
#[doc(hidden)]
pub mod managed_chat;
#[cfg(test)]
pub(crate) use launch_names::bounded_bash_names;
#[cfg(unix)]
pub(crate) use launch_names::launch_locale_is_safe;
#[doc(hidden)]
pub use launch_names::{bash_launch_environment_names, bash_launch_locale_is_safe};

#[cfg(all(test, unix))]
mod git_hooks_tests;
#[cfg(all(test, unix))]
mod hook_resolver_tests;
#[cfg(unix)]
mod host_path;
pub(crate) mod terminal_history;
#[cfg(any(windows, test))]
mod windows_gh_entry;
pub(crate) mod worker_shell;
#[cfg(unix)]
pub use host_path::HostPathEntries;
#[cfg(unix)]
pub(crate) use host_path::ManagedPathEntry;

pub const GIT_HOOKS_DIR_NAME: &str = "git-hooks";
const ALFONSO_TEST_THREADS_FILE: &str = "alfonso-test-threads";
const MAX_WORKER_TEST_THREADS: u32 = 256;
const NEXT_TEST_THREADS_ENV: &str = "NEXTEST_TEST_THREADS";
const RUST_TEST_THREADS_ENV: &str = "RUST_TEST_THREADS";
const GIT_HOOKS_QUARANTINE_DIR_NAME: &str = "quarantine";
const PREPARE_COMMIT_MSG: &str = "prepare-commit-msg";
const CONFIGURED_HOOK_EVENT: &str = "hook.aft-managed-co-author.event";
const CONFIGURED_HOOK_COMMAND: &str = "hook.aft-managed-co-author.command";
const CONFIGURED_HOOK_ENV: &str = "AFT_GIT_CONFIGURED_HOOK";
const HOOKS_PATH_KEY: &str = "core.hooksPath";
// This is the complete hook inventory documented by `githooks(5)`, including
// receive-side and specialized hooks. Agent Git can operate on bare repositories
// and invoke less-common porcelain, so limiting dispatch to commit hooks would
// silently disable repository policy for those operations.
const MANAGED_GIT_HOOK_NAMES: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    PREPARE_COMMIT_MSG,
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
    "reference-transaction",
];
const GIT_CO_AUTHOR_ENV: &str = "AFT_GIT_CO_AUTHOR";
const GIT_CO_AUTHOR_LINE_ENV: &str = "AFT_GIT_CO_AUTHOR_LINE";
static COAUTHOR_LOOKUP: std::sync::OnceLock<fn() -> Option<String>> = std::sync::OnceLock::new();

#[doc(hidden)]
pub fn register_coauthor_lookup(lookup: fn() -> Option<String>) {
    let _ = COAUTHOR_LOOKUP.set(lookup);
}

const STORAGE_DIR_ENV: &str = "AFT_STORAGE_DIR";
const GH_SHIM_STATE_DIR_ENV: &str = "AFT_GH_SHIM_STATE_DIR";
const SUBC_CREDENTIAL_ENV_PREFIX: &str = "SUBC_";
const SUBC_IDENTITY_ENV_KEYS: [&str; 3] = [
    subc_protocol::SUBC_MODULE_ID_ENV,
    subc_protocol::SUBC_LAUNCH_NONCE_ENV,
    // Names the descriptor the daemon passed the nonce through. It is removed
    // along with the nonce: a child that inherited this variable without the
    // pipe would read and close whatever unrelated descriptor it has at that
    // number.
    subc_os::launch_nonce::LAUNCH_NONCE_FD_ENV,
];

static WORKER_TEST_THREAD_LOGGED_WORKTREES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[derive(Debug, PartialEq, Eq)]
enum WorkerTestThreadBudgetIssue {
    Invalid(&'static str),
    Oversized(String),
}

/// Supply bounded test-run concurrency to a worker-preset bash child without
/// replacing a value the caller already chose.
#[doc(hidden)]
pub fn inject_worker_test_threads(project_root: &Path, environment: &mut HashMap<String, String>) {
    inject_worker_test_threads_with(project_root, environment, |name| {
        std::env::var_os(name).is_some()
    });
}

fn inject_worker_test_threads_with(
    project_root: &Path,
    environment: &mut HashMap<String, String>,
    inherited_has: impl Fn(&str) -> bool,
) {
    let missing = [NEXT_TEST_THREADS_ENV, RUST_TEST_THREADS_ENV]
        .into_iter()
        .filter(|name| !has_test_thread_override(environment, name) && !inherited_has(name))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return;
    }

    let threads = match worker_test_thread_budget(project_root) {
        Ok(Some(threads)) => threads,
        Ok(None) => return,
        Err(issue) => {
            log_worker_test_thread_skipped_once(project_root, issue);
            return;
        }
    };
    let threads = threads.to_string();
    for name in missing {
        environment.insert(name.to_string(), threads.clone());
    }
}

/// Whether `name` is one of the worker test-thread budget names AFT fills in.
/// A configured `bash.env` value for either must not reach this budget, and
/// the config loader refuses both, so a caller that merges configuration into
/// a launch environment drops them first.
#[doc(hidden)]
pub fn is_worker_test_thread_env_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name == NEXT_TEST_THREADS_ENV || name == RUST_TEST_THREADS_ENV
}

fn has_test_thread_override(environment: &HashMap<String, String>, name: &str) -> bool {
    #[cfg(windows)]
    {
        environment.keys().any(|key| key.eq_ignore_ascii_case(name))
    }
    #[cfg(not(windows))]
    {
        environment.contains_key(name)
    }
}

fn worker_test_thread_budget_path(project_root: &Path) -> Option<PathBuf> {
    project_root.parent().map(|worktree_parent| {
        worktree_parent
            .join(".cargo")
            .join(ALFONSO_TEST_THREADS_FILE)
    })
}

/// Reject oversized budgets instead of letting a corrupt file overwhelm the
/// shared machine; valid values are always between one and 256 threads.
fn worker_test_thread_budget(
    project_root: &Path,
) -> Result<Option<u32>, WorkerTestThreadBudgetIssue> {
    let Some(path) = worker_test_thread_budget_path(project_root) else {
        return Err(WorkerTestThreadBudgetIssue::Invalid(
            "worktree has no parent directory",
        ));
    };
    let contents = match fs::read(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(WorkerTestThreadBudgetIssue::Invalid(
                    "budget file is unreadable",
                )),
            };
        }
        Err(_) => {
            return Err(WorkerTestThreadBudgetIssue::Invalid(
                "budget file is unreadable",
            ))
        }
    };
    let Ok(contents) = std::str::from_utf8(&contents) else {
        return Err(WorkerTestThreadBudgetIssue::Invalid(
            "budget file is not valid UTF-8",
        ));
    };
    let Some(digits) = contents.strip_suffix('\n') else {
        return Err(WorkerTestThreadBudgetIssue::Invalid(
            "budget file must contain a decimal integer and newline",
        ));
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(WorkerTestThreadBudgetIssue::Invalid(
            "budget file does not contain a positive decimal integer",
        ));
    }
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Err(WorkerTestThreadBudgetIssue::Invalid(
            "budget file does not contain a positive decimal integer",
        ));
    }
    if significant.len() > 3 || (significant.len() == 3 && significant > "256") {
        return Err(WorkerTestThreadBudgetIssue::Oversized(digits.to_string()));
    }
    significant.parse::<u32>().map(Some).map_err(|_| {
        WorkerTestThreadBudgetIssue::Invalid(
            "budget file does not contain a positive decimal integer",
        )
    })
}

fn log_worker_test_thread_skipped_once(worktree: &Path, issue: WorkerTestThreadBudgetIssue) {
    with_worker_test_thread_log_once(worktree, || match issue {
        WorkerTestThreadBudgetIssue::Invalid(reason) => {
            log::debug!(
                "skipping worker test thread budget for {}: {reason}",
                worktree.display()
            );
        }
        WorkerTestThreadBudgetIssue::Oversized(value) => {
            let path = worker_test_thread_budget_path(worktree)
                .unwrap_or_else(|| PathBuf::from(ALFONSO_TEST_THREADS_FILE));
            log::warn!(
                    "worker test thread budget file {} contains value {}; skipping budget for {} because budgets above {MAX_WORKER_TEST_THREADS} are invalid",
                    path.display(),
                    value,
                    worktree.display()
                );
        }
    });
}

fn with_worker_test_thread_log_once(worktree: &Path, log: impl FnOnce()) {
    let logged = WORKER_TEST_THREAD_LOGGED_WORKTREES.get_or_init(Default::default);
    let Ok(mut logged) = logged.lock() else {
        return;
    };
    if logged.insert(worktree.to_path_buf()) {
        log();
    }
}

/// Git for Windows runs shebang hooks through its bundled POSIX shell, so the
/// same dispatcher bytes work there and on Unix. Only the repository hook
/// receives Git's stdin; resolver probes have closed input and a deadline.
const GIT_HOOK_DISPATCHER_TEMPLATE: &str = r#"#!/bin/sh
# AFT selects this hook through the agent child's environment. It does not alter
# the repository or the user's Git configuration.
hook_name=@HOOK_NAME@
# A worktree hook may have recorded this dispatcher as its original hooks path
# and exec back to it. File identity alone cannot detect that indirect cycle.
# Exec preserves the PID; a separate Git invocation from a hook has a new PID
# and must still run its own repository policy.
# A worktree wrapper may still chain to the dispatcher it captured before Git
# ran directory hooks natively. Finish that chain at the common hooks directory
# without selecting the wrapper again or repeating configured attribution.
if [ "${AFT_GIT_HOOK_DISPATCH_OWNER:-}" = "$$:$hook_name" ]; then
  reentered=1
else
  reentered=
  AFT_GIT_HOOK_DISPATCH_OWNER="$$:$hook_name"
  export AFT_GIT_HOOK_DISPATCH_OWNER
fi

"#;

const HOOK_BOUNDED_PROBE: &str = r#"bounded_probe() (
  # A resolver may spawn children that retain stdout after it exits or is killed.
  # Capture into a private regular file: reading a pipe to EOF could otherwise
  # keep the caller's command substitution open beyond the watchdog deadline.
  probe_output=$(mktemp "${TMPDIR:-/tmp}/aft-git-probe.XXXXXXXXXX") || return 125
  trap 'rm -f "$probe_output"' 0
  # Resolver commands do not consume hook input. The watchdog owns and reaps its
  # timer; none of its output may keep a resolver command-substitution pipe open.
  "$@" </dev/null >"$probe_output" &
  probe_pid=$!
  # Read the timer PID only after the watchdog has started its child. Both the
  # watchdog and timer close the publication pipe so this substitution ends
  # immediately, not when the deadline expires. Cancellation kills the timer
  # directly: a shell can lose a signal sent to it while forking or entering wait.
  timer_pid=$(
    (
      # Explicit exec makes $! the timer itself even on shells that otherwise
      # retain an intermediate shell for background commands. Close the PID pipe
      # in the timer too; it must not keep the reader waiting until the deadline.
      ( exec sleep 30 ) 3>&- &
      timer_pid=$!
      printf '%s\n' "$timer_pid" >&3
      exec 3>&-
      wait "$timer_pid" 2>/dev/null
      timer_status=$?
      # SIGKILL denotes cancellation; only an uncancelled timer kills the probe.
      if [ "$timer_status" -ne 137 ]; then
        kill -KILL "$probe_pid" 2>/dev/null
      fi
    ) 3>&1 </dev/null >/dev/null 2>&1 &
  )
  # SIGKILL cannot run shell cleanup. If the hook itself is killed externally,
  # the detached watchdog still finishes within the 30-second deadline.
  wait "$probe_pid" 2>/dev/null
  probe_status=$?
  kill -KILL "$timer_pid" 2>/dev/null || :
  cat "$probe_output" || return 125
  # Git uses 128 for ordinary errors, including --show-toplevel in a bare
  # repository. Only the watchdog's SIGKILL status denotes a deadline here.
  if [ "$probe_status" -eq 137 ]; then
    return 124
  fi
  return "$probe_status"
)

probe_value() {
  bounded_probe "$@" 2>/dev/null
  probe_status=$?
  # An absent config key is normal; a stalled resolver is not. Do not turn a
  # timeout into an empty path that silently skips repository policy.
  if [ "$probe_status" -eq 124 ]; then
    printf '%s\n' "AFT stopped this Git command: Git didn't answer within 30 seconds when AFT looked for the repository's $hook_name hook. Run it again." >&2
    return 124
  fi
  if [ "$probe_status" -eq 125 ]; then
    printf '%s\n' "AFT: $hook_name could not capture resolver output" >&2
    return 125
  fi
  return 0
}
"#;

const GIT_HOOK_RESOLUTION: &str = r#"
# Like probe_value, but returns the resolver's own exit status when it neither
# timed out nor lost its output, so a caller can tell an absent config key (1)
# from an option this Git does not know (129).
probe_value_status() {
  probe_value "$@" || return
  return "$probe_status"
}
if [ "${AFT_GIT_CONFIGURED_HOOK:-}" = 1 ] && [ -z "$reentered" ]; then
  selected_hooks=$(probe_value_status git config --show-scope --get core.hooksPath)
  case "$?" in
    124|125) exit 1 ;;
  esac
  # Never let an inherited marker alone suppress policy. A legacy launch still
  # selects its dispatcher with a command-scope core.hooksPath.
  case "$selected_hooks" in
    command*) ;;
    *) reentered=1 ;;
  esac
fi
if [ -z "$reentered" ]; then
  : # Most hooks have no attribution pre-dispatch step.
@PRE_DISPATCH@
fi
dispatch_candidate() {
  candidate=$1
  shift
  if [ -x "$candidate" ]; then
    # A repository may explicitly point core.hooksPath back at AFT's managed
    # directory. Identity comparison also catches symlink and hard-link loops.
    if [ "$candidate" -ef "$0" ] 2>/dev/null; then
      return
    fi
    exec "$candidate" "$@"
  fi
}

nl='
'
tab=$(printf '\t')

is_absolute_dir() {
  case "$1" in
    /*|[A-Za-z]:[\\/]*) [ -d "$1" ] ;;
    *) return 1 ;;
  esac
}

# Every resolver call starts a Git process, and reference-transaction runs for
# each phase of every ref update, so one call reads the repository layout. Git
# prints one line per option, in order. In a bare repository, or inside a Git
# directory, --show-toplevel fails with 128 before printing anything; the
# absolute Git directory then stands in for the work tree.
#
# Git prints paths verbatim, so a newline inside a path adds a line and the
# lines no longer map to the options. Only the expected number of lines, with
# the absolute paths naming existing directories, is accepted; anything else
# (a newline in a path, or older Git that printed nothing for --show-toplevel
# in a bare repository) falls back to one query per value, each captured whole.
repo_root=
git_dir=
layout_known=
repo_info=$(probe_value git rev-parse --show-toplevel --absolute-git-dir --git-common-dir) || exit 1
if [ -n "$repo_info" ]; then
  case "$repo_info" in
    *"$nl"*"$nl"*"$nl"*) ;;
    *"$nl"*"$nl"*)
      repo_root=${repo_info%%"$nl"*}
      rest=${repo_info#*"$nl"}
      absolute_git_dir=${rest%%"$nl"*}
      git_dir=${rest#*"$nl"}
      if is_absolute_dir "$repo_root" && is_absolute_dir "$absolute_git_dir" && [ -n "$git_dir" ]; then
        layout_known=1
      fi
      ;;
  esac
else
  repo_info=$(probe_value git rev-parse --absolute-git-dir --git-common-dir) || exit 1
  if [ -z "$repo_info" ]; then
    # Not inside a repository at all.
    exit 0
  fi
  case "$repo_info" in
    *"$nl"*"$nl"*) ;;
    *"$nl"*)
      repo_root=${repo_info%%"$nl"*}
      git_dir=${repo_info#*"$nl"}
      if is_absolute_dir "$repo_root" && [ -n "$git_dir" ]; then
        layout_known=1
      fi
      ;;
  esac
fi
if [ -z "$layout_known" ]; then
  git_dir=
  repo_root=$(probe_value git rev-parse --show-toplevel) || exit 1
  if [ -z "$repo_root" ]; then
    repo_root=$(probe_value git rev-parse --absolute-git-dir) || exit 1
  fi
fi
if [ -z "$repo_root" ]; then
  exit 0
fi

# Resolve core.hooksPath from configuration scopes in descending precedence:
# worktree > local > global > system. The ambient environment injects a
# command-scope core.hooksPath pointing to this dispatcher, so command-scope
# values are ignored; the remaining scopes reflect the hook path Git would have
# resolved natively. Within a scope the last value wins, and an empty value
# counts as unset, as with `git config <scope> --get`. Include directives stay
# unread, as they are for a query naming one scope.
configured_hooks=
if [ -z "$reentered" ]; then
config_values=$(probe_value_status git config --no-includes --show-scope --get-all core.hooksPath)
config_status=$?
case "$config_status" in
  124|125) exit 1 ;;
  0|1) scoped_config=1 ;;
  # Git before 2.26 has no --show-scope.
  *) scoped_config= ;;
esac
if [ -n "$scoped_config" ]; then
  # Status 1 means no scope sets the key. Each line is "<scope><TAB><value>",
  # and Git reads the scopes in the order system, global, local, worktree,
  # command. Values are printed verbatim, so a newline inside a value splits it
  # across lines: any line that is not a known scope and a tab, or a scope that
  # comes before the previous line's scope, means the records cannot be
  # trusted, and the per-scope queries below read each value whole instead.
  worktree_hooks=
  local_hooks=
  global_hooks=
  system_hooks=
  previous_rank=0
  rest=$config_values
  while [ -n "$rest" ]; do
    line=${rest%%"$nl"*}
    case "$rest" in
      *"$nl"*) rest=${rest#*"$nl"} ;;
      *) rest= ;;
    esac
    case "$line" in
      *"$tab"*) ;;
      *) scoped_config=; break ;;
    esac
    scope=${line%%"$tab"*}
    value=${line#*"$tab"}
    case "$scope" in
      system) rank=1; system_hooks=$value ;;
      global) rank=2; global_hooks=$value ;;
      local) rank=3; local_hooks=$value ;;
      worktree) rank=4; worktree_hooks=$value ;;
      command) rank=5 ;;
      *) scoped_config=; break ;;
    esac
    if [ "$rank" -lt "$previous_rank" ]; then
      scoped_config=
      break
    fi
    previous_rank=$rank
  done
fi
if [ -n "$scoped_config" ]; then
  for configured_hooks in "$worktree_hooks" "$local_hooks" "$global_hooks" "$system_hooks"; do
    if [ -n "$configured_hooks" ]; then
      break
    fi
  done
else
  for scope in --worktree --local --global --system; do
    configured_hooks=$(probe_value git config "$scope" --get core.hooksPath) || exit 1
    if [ -n "$configured_hooks" ]; then
      break
    fi
  done
fi

if [ -n "$configured_hooks" ]; then
  case "$configured_hooks" in
    /*|[A-Za-z]:[\\/]*) candidate="$configured_hooks/$hook_name" ;;
    \~/*) candidate="${HOME:-}${configured_hooks#\~}/$hook_name" ;;
    *) candidate="$repo_root/$configured_hooks/$hook_name" ;;
  esac
  dispatch_candidate "$candidate" "$@"
  # When core.hooksPath is configured, Git checks only that directory and does
  # not fall back to the default hooks directory if the hook is absent.
  exit 0
fi
fi

# Do not use `git rev-parse --git-path hooks/...` here: it honors the injected
# core.hooksPath and resolves this dispatcher back to itself.
# On reentry the configured directory has already run its policy. Complete its
# chain with Git's native common-directory hooks, not the configured wrapper
# again. A native hook can itself chain to AFT, so visit that fallback only once
# in this exec chain. Separate Git processes do not share this PID identity.
if [ "${AFT_GIT_HOOK_NATIVE_OWNER:-}" = "$$:$hook_name" ]; then
  exit 0
fi
AFT_GIT_HOOK_NATIVE_OWNER="$$:$hook_name"
export AFT_GIT_HOOK_NATIVE_OWNER
# The layout query above supplied the common Git directory. When that query
# could not be trusted, ask for it separately, then for the Git directory if
# the common one is empty.
if [ -z "$layout_known" ]; then
  git_dir=$(probe_value git rev-parse --git-common-dir) || exit 1
fi
if [ -z "$git_dir" ]; then
  git_dir=$(probe_value git rev-parse --git-dir) || exit 1
fi
if [ -n "$git_dir" ]; then
  case "$git_dir" in
    /*|[A-Za-z]:[\\/]*) candidate="$git_dir/hooks/$hook_name" ;;
    *) candidate="$repo_root/$git_dir/hooks/$hook_name" ;;
  esac
  dispatch_candidate "$candidate" "$@"
fi

# Git does not search .githooks natively; do not add a second policy directory
# when completing an already-selected repository hook's chain.
if [ -n "$reentered" ]; then
  exit 0
fi
dispatch_candidate "$repo_root/.githooks/$hook_name" "$@"
exit 0
"#;

const PREPARE_COMMIT_MSG_PRE_DISPATCH: &str = r#"# Agent-labeled commits are joint work too, so subjects such as "mason:" do not
# receive an attribution exemption. Attribution runs before the repository hook
# so that hook can validate or amend the resulting message.
msg_file=$1
mode=${AFT_GIT_CO_AUTHOR:-off}
line=

case "$mode" in
  off|'') ;;
  auto) line=${AFT_GIT_CO_AUTHOR_LINE:-} ;;
  *) line="Co-authored-by: $mode" ;;
esac

if [ -n "$line" ]; then
  identity=${line#Co-authored-by: }
  probe_value git interpret-trailers --in-place --if-exists doNothing \
    --trailer "Co-authored-by=$identity" "$msg_file" || exit 1
fi
"#;

/// Length, in hex characters, of the content key that names one hook set.
const GIT_HOOK_SET_KEY_LEN: usize = 32;

/// The complete dispatcher set and the key derived from its bytes. Every hook
/// name and body feeds the key, so any template change yields a new directory
/// while identical content always resolves to the same one. Older keys remain
/// valid aliases: maintenance upgrades AFT-owned scripts there in place because
/// worktree managers may have recorded those paths in their own hook chains.
struct ManagedGitHookSet {
    hooks: Vec<(&'static str, String)>,
    key: String,
}

fn managed_git_hook_set() -> &'static ManagedGitHookSet {
    static SET: OnceLock<ManagedGitHookSet> = OnceLock::new();
    SET.get_or_init(|| {
        let hooks = MANAGED_GIT_HOOK_NAMES
            .iter()
            .map(|name| (*name, managed_git_hook_contents(name)))
            .collect::<Vec<_>>();
        let mut hasher = blake3::Hasher::new();
        for (name, contents) in &hooks {
            // Length-prefix both fields so no two different sets can serialize
            // to the same byte stream.
            hasher.update(&(name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(&(contents.len() as u64).to_le_bytes());
            hasher.update(contents.as_bytes());
        }
        let key = hasher.finalize().to_hex()[..GIT_HOOK_SET_KEY_LEN].to_string();
        ManagedGitHookSet { hooks, key }
    })
}

/// Directory that git's `core.hooksPath` points at for governed children.
///
/// The dispatchers are identical for every storage root, so they live once per
/// user in a directory named by their content key rather than once per storage
/// root. macOS scans every newly created executable on its first run; one
/// shared copy costs one scan per hook version instead of one per storage root
/// (and, in the test suite, one per test).
pub fn managed_git_hooks_dir(storage_root: &Path) -> PathBuf {
    managed_git_hooks_root_from(
        crate::environment::non_empty_os_var,
        cfg!(windows),
        storage_root,
    )
    .join(&managed_git_hook_set().key)
}

/// Configured hooks are not directory hooks, even when Git is using the legacy
/// dispatcher directory. Keep their entry point separate from that inventory.
pub fn configured_git_hooks_dir(storage_root: &Path) -> PathBuf {
    managed_git_hooks_root_from(
        crate::environment::non_empty_os_var,
        cfg!(windows),
        storage_root,
    )
    .join("configured")
}

fn configured_hook_command(directory: &Path) -> Option<String> {
    let path = directory.join(PREPARE_COMMIT_MSG);
    let path = path.to_str()?;
    // Git parses this as shell text. Git for Windows' shell recognizes drive
    // and UNC paths with forward slashes; Unix backslashes are literal bytes.
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    Some(format!("'{}'", path.replace('\'', "'\\''")))
}

/// Parent of the content-keyed hook directories. It follows the per-user AFT
/// cache root the TypeScript side already uses for downloaded binaries
/// (`getAftCacheRoot`): `AFT_CACHE_DIR` when set, then `%LOCALAPPDATA%\aft`
/// on Windows, otherwise `$XDG_CACHE_HOME/aft` or `~/.cache/aft`. Only absolute
/// values count, so a relative variable cannot move hooks under whatever
/// directory a child happens to start in. With no usable home at all the set
/// stays under the storage root, where it lived before.
///
/// The test gate (`scripts/rust-test-gate.sh`) exports one `XDG_CACHE_HOME`
/// for the whole run, so every test shares the same hook set too.
fn managed_git_hooks_root_from(
    lookup: impl Fn(&str) -> Option<OsString>,
    windows: bool,
    storage_root: &Path,
) -> PathBuf {
    let absolute = |name: &str| {
        lookup(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let cache_root = absolute("AFT_CACHE_DIR").or_else(|| {
        let base = if windows {
            absolute("LOCALAPPDATA")
                .or_else(|| absolute("APPDATA"))
                .or_else(|| {
                    absolute("USERPROFILE")
                        .or_else(|| absolute("HOME"))
                        .map(|home| home.join("AppData").join("Local"))
                })
        } else {
            absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        };
        base.map(|base| base.join("aft"))
    });
    cache_root
        .unwrap_or_else(|| storage_root.to_path_buf())
        .join(GIT_HOOKS_DIR_NAME)
}

/// True when a `core.hooksPath` value was selected by AFT: either a
/// content-keyed hook directory, or the per-storage-root directory that older
/// daemons injected (an inherited environment may still carry that value).
fn is_managed_git_hooks_path(value: &Path, storage_root: &Path) -> bool {
    let cache_root =
        managed_git_hooks_root_from(|name| std::env::var_os(name), cfg!(windows), storage_root);
    let legacy_root = storage_root.join(GIT_HOOKS_DIR_NAME);
    if value == cache_root || value == legacy_root {
        return true;
    }
    let keyed = value
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.len() == GIT_HOOK_SET_KEY_LEN && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
    keyed
        && value
            .parent()
            .is_some_and(|parent| parent == cache_root || parent == legacy_root)
}

fn git_config_count<V: AsRef<std::ffi::OsStr>>(environment: &HashMap<String, V>) -> Option<usize> {
    git_config_count_with(environment.len(), |name| {
        environment.get(name).map(AsRef::as_ref)
    })
}

pub(crate) fn git_config_count_with<'a>(
    environment_len: usize,
    get: impl Fn(&str) -> Option<&'a std::ffi::OsStr>,
) -> Option<usize> {
    let Some(value) = get("GIT_CONFIG_COUNT") else {
        return Some(0);
    };
    let value = value.to_str()?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let count = value.parse::<usize>().ok()?;
    // Each counted entry needs both a key and value. This also bounds work on
    // malformed counts without imposing a new limit on valid Git configuration.
    if count > environment_len / 2 || count >= i32::MAX as usize {
        return None;
    }
    (0..count)
        .all(|index| {
            get(&format!("GIT_CONFIG_KEY_{index}")).is_some()
                && get(&format!("GIT_CONFIG_VALUE_{index}")).is_some()
        })
        .then_some(count)
}

#[cfg(test)]
fn append_managed_git_config(environment: &mut HashMap<String, String>, storage_root: &Path) {
    select_managed_git_config(environment, storage_root, false);
}

/// Append after the caller's numbered settings to retain their order and values.
fn select_managed_git_config(
    environment: &mut HashMap<String, String>,
    storage_root: &Path,
    configured: bool,
) {
    // Re-injection into the same map must not stack a second managed entry.
    remove_managed_git_config(environment, storage_root);
    environment.remove(CONFIGURED_HOOK_ENV);
    if configured {
        if let Some(command) = configured_hook_command(&configured_git_hooks_dir(storage_root)) {
            let count = git_config_count(environment).unwrap_or(0);
            environment.insert(
                format!("GIT_CONFIG_KEY_{count}"),
                CONFIGURED_HOOK_EVENT.into(),
            );
            environment.insert(
                format!("GIT_CONFIG_VALUE_{count}"),
                PREPARE_COMMIT_MSG.into(),
            );
            environment.insert(
                format!("GIT_CONFIG_KEY_{}", count + 1),
                CONFIGURED_HOOK_COMMAND.into(),
            );
            environment.insert(format!("GIT_CONFIG_VALUE_{}", count + 1), command);
            environment.insert("GIT_CONFIG_COUNT".into(), (count + 2).to_string());
            environment.insert(CONFIGURED_HOOK_ENV.into(), "1".into());
            return;
        }
    }
    let count = git_config_count(environment).unwrap_or(0);
    environment.insert("GIT_CONFIG_COUNT".into(), (count + 1).to_string());
    environment.insert(format!("GIT_CONFIG_KEY_{count}"), HOOKS_PATH_KEY.into());
    environment.insert(
        format!("GIT_CONFIG_VALUE_{count}"),
        managed_git_hooks_dir(storage_root)
            .to_string_lossy()
            .into_owned(),
    );
}

const SECRET_PROXY_GIT_KEYS: [&str; 5] = [
    "http.proxy",
    "http.sslCAInfo",
    "credential.helper",
    "core.askPass",
    "http.proxyAuthMethod",
];

/// Added for a verified Git for Windows, which by default uses the Windows TLS
/// library (Schannel). Unless Git's configuration names that backend, Schannel
/// requires a revocation answer, which the per-call CA can't give. Once it is named,
/// Git ignores the CA bundle unless told to use it. `best-effort` is Git's own
/// default for the named backend: it accepts a missing revocation answer and still
/// rejects a certificate known to be revoked.
const SCHANNEL_GIT_SETTINGS: [(&str, &str); 3] = [
    ("http.sslBackend", "schannel"),
    ("http.schannelUseSSLCAInfo", "true"),
    ("http.schannelCheckRevoke", "best-effort"),
];

/// On Windows a command has a console that nobody sees. When ssh asks there, for
/// example whether a server is the right one, it waits forever. With these it asks
/// a program that doesn't exist instead, and ends with an error at once.
#[cfg(windows)]
pub(crate) const NO_SSH_QUESTIONS: [(&str, &str); 2] = [
    ("SSH_ASKPASS_REQUIRE", "force"),
    ("SSH_ASKPASS", "aft-commands-cannot-answer-questions"),
];

/// Append per-call Git transport settings after existing Git configuration entries.
/// These values are injected at exec only, never into the persisted task payload.
pub(crate) fn append_secret_proxy_git_config(
    environment: &mut HashMap<String, String>,
    proxy: &str,
    bundle: &Path,
    schannel: bool,
) {
    environment.retain(|name, _| {
        !name.eq_ignore_ascii_case("GIT_ASKPASS") && !name.eq_ignore_ascii_case("SSH_ASKPASS")
    });
    environment.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    let count = git_config_count(environment).unwrap_or(0);
    // Git's default waits for a challenge. The call already has its proxy
    // credentials, so send Basic on the first CONNECT instead of retrying.
    let bundle = bundle.to_string_lossy();
    let values = [proxy, &bundle, "", "", "basic"];
    let settings = SECRET_PROXY_GIT_KEYS
        .into_iter()
        .zip(values)
        .chain(SCHANNEL_GIT_SETTINGS.into_iter().filter(|_| schannel))
        .collect::<Vec<_>>();
    for (offset, &(key, value)) in settings.iter().enumerate() {
        let index = count + offset;
        environment.insert(format!("GIT_CONFIG_KEY_{index}"), key.into());
        environment.insert(format!("GIT_CONFIG_VALUE_{index}"), value.into());
    }
    environment.insert(
        "GIT_CONFIG_COUNT".into(),
        (count + settings.len()).to_string(),
    );
    environment.insert("AFT_MANAGED_GIT_PROXY".into(), count.to_string());
}

/// A build server cannot read local managed scripts or use the local proxy.
/// Repack only the numbered Git entries, without discarding the user's config.
pub(crate) fn remove_local_git_settings(
    environment: &mut crate::sandbox_spawn::ChildEnvironment,
    storage_root: &Path,
) {
    let mut git = HashMap::new();
    environment.retain(|name, value| {
        if let Some(name) = name.to_str().filter(|name| is_git_config_env(name)) {
            git.insert(name.to_owned(), value.clone());
            false
        } else {
            !matches!(
                name.to_str(),
                Some(CONFIGURED_HOOK_ENV | GIT_CO_AUTHOR_ENV | GIT_CO_AUTHOR_LINE_ENV)
            )
        }
    });
    remove_managed_git_config(&mut git, storage_root);
    environment.extend(git.into_iter().map(|(name, value)| (name.into(), value)));
}

pub(crate) fn is_git_config_env(name: &str) -> bool {
    name.starts_with("GIT_CONFIG_")
        || matches!(name, "AFT_MANAGED_GIT_PROXY" | "GIT_TERMINAL_PROMPT")
}

fn remove_managed_git_config<V: AsRef<std::ffi::OsStr> + From<String> + Clone>(
    environment: &mut HashMap<String, V>,
    storage_root: &Path,
) {
    let Some(count) = git_config_count(environment) else {
        return;
    };
    let proxy_len = SECRET_PROXY_GIT_KEYS.len();
    let managed_proxy = environment
        .remove("AFT_MANAGED_GIT_PROXY")
        .and_then(|value| {
            value
                .as_ref()
                .to_str()
                .and_then(|value| value.parse::<usize>().ok())
        })
        .filter(|start| start.checked_add(proxy_len).is_some_and(|end| end <= count))
        .filter(|start| {
            SECRET_PROXY_GIT_KEYS
                .into_iter()
                .enumerate()
                .all(|(offset, key)| {
                    environment[&format!("GIT_CONFIG_KEY_{}", start + offset)].as_ref()
                        == std::ffi::OsStr::new(key)
                })
        });
    if managed_proxy.is_some() {
        environment.remove("GIT_TERMINAL_PROMPT");
    }
    let schannel = managed_proxy
        .map(|start| start + proxy_len)
        .is_some_and(|start| {
            SCHANNEL_GIT_SETTINGS
                .iter()
                .enumerate()
                .all(|(offset, (key, _))| {
                    environment
                        .get(&format!("GIT_CONFIG_KEY_{}", start + offset))
                        .is_some_and(|name| name.as_ref() == std::ffi::OsStr::new(key))
                })
        });
    let proxy_len = proxy_len
        + if schannel {
            SCHANNEL_GIT_SETTINGS.len()
        } else {
            0
        };
    let configured_command = configured_hook_command(&configured_git_hooks_dir(storage_root));
    let get = |kind, index| environment[&format!("GIT_CONFIG_{kind}_{index}")].as_ref();
    let is_configured_pair = |index| {
        index + 1 < count
            && get("KEY", index) == CONFIGURED_HOOK_EVENT
            && get("VALUE", index) == PREPARE_COMMIT_MSG
            && get("KEY", index + 1) == CONFIGURED_HOOK_COMMAND
            && configured_command
                .as_deref()
                .is_some_and(|command| get("VALUE", index + 1) == command)
    };
    let mut entries = Vec::new();
    for index in 0..count {
        if managed_proxy.is_some_and(|start| (start..start + proxy_len).contains(&index))
            || is_configured_pair(index)
            || (index > 0 && is_configured_pair(index - 1))
        {
            continue;
        }
        let key = environment[&format!("GIT_CONFIG_KEY_{index}")].clone();
        let value = environment[&format!("GIT_CONFIG_VALUE_{index}")].clone();
        if key.as_ref() != std::ffi::OsStr::new(HOOKS_PATH_KEY)
            || !is_managed_git_hooks_path(Path::new(value.as_ref()), storage_root)
        {
            entries.push((key, value));
        }
    }
    if entries.len() == count {
        return;
    }
    for index in 0..count {
        environment.remove(&format!("GIT_CONFIG_KEY_{index}"));
        environment.remove(&format!("GIT_CONFIG_VALUE_{index}"));
    }
    if entries.is_empty() {
        environment.remove("GIT_CONFIG_COUNT");
    } else {
        environment.insert(
            "GIT_CONFIG_COUNT".into(),
            V::from(entries.len().to_string()),
        );
        for (index, (key, value)) in entries.into_iter().enumerate() {
            environment.insert(format!("GIT_CONFIG_KEY_{index}"), key);
            environment.insert(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
    }
}

fn managed_git_hook_contents(hook_name: &str) -> String {
    let pre_dispatch = if hook_name == PREPARE_COMMIT_MSG {
        PREPARE_COMMIT_MSG_PRE_DISPATCH
    } else {
        ""
    };
    GIT_HOOK_DISPATCHER_TEMPLATE.replace("@HOOK_NAME@", hook_name)
        + HOOK_BOUNDED_PROBE
        + &GIT_HOOK_RESOLUTION.replace("@PRE_DISPATCH@", pre_dispatch)
}

/// Refresh managed files during configure or immediately before a child spawn.
/// Opting out only affects main-agent PATH; never unlink the shared `gh` entry
/// because workers depend on it regardless of the main-agent setting.
pub fn maintain(config: &Config, storage_root: &Path) -> Result<(), String> {
    maintain_with_probe(config, storage_root, probe_gh_shim_binary)
}

#[cfg(any(unix, windows))]
pub(crate) fn managed_sandbox_paths(
    config: &Config,
    storage_root: &Path,
    worker: bool,
) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let use_shim = crate::gh_shim::automatic::interposed(&config.github) || worker;
    if use_shim {
        paths.push(crate::pinned_executable::shims_dir(storage_root));
    }
    if config.git.co_author != "off" {
        paths.push(managed_git_hooks_dir(storage_root));
        paths.push(configured_git_hooks_dir(storage_root));
    }
    if use_shim || config.git.co_author == "auto" {
        let binary = shim_binary(config)?;
        // macOS checks a program in an app folder against the folder's other
        // files, so they need the same protection as the program.
        paths.extend(crate::pinned_executable::app_folder(&binary));
        paths.push(binary);
    }
    #[cfg(target_os = "macos")]
    paths.extend(crate::pinned_executable::launch_folders());
    Ok(paths)
}

fn maintain_with_probe(
    config: &Config,
    storage_root: &Path,
    probe: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let shims_dir = crate::pinned_executable::shims_dir(storage_root);
    if crate::gh_shim::automatic::interposed(&config.github)
        || crate::sandbox_spawn::worker_jail_active()
    {
        let binary = shim_binary(config)?;
        match reject_self_referential_pin(&binary, &shims_dir).and_then(|()| probe(&binary)) {
            Ok(()) => ensure_gh_entry(&shims_dir, &binary)?,
            Err(reason) => {
                crate::slog_warn!(
                    "agent_child_env: refusing gh shim candidate {}: {reason}",
                    binary.display()
                );
                if !existing_gh_entry_is_valid(&shims_dir) {
                    ensure_refusing_gh_entry(&shims_dir)?;
                }
            }
        }
    }

    if config.git.co_author != "off" {
        ensure_git_hooks(storage_root)?;
    }
    Ok(())
}

/// Install the managed git hooks that `git.co_author` needs, without touching
/// the gh shim. A live config reload turning co-author attribution on calls
/// this without changing the shim.
#[doc(hidden)]
pub fn ensure_git_hooks(storage_root: &Path) -> Result<(), String> {
    ensure_managed_git_hooks(&managed_git_hooks_dir(storage_root))?;
    ensure_configured_git_hook(&configured_git_hooks_dir(storage_root))
}

fn ensure_configured_git_hook(directory: &Path) -> Result<(), String> {
    let _maintenance = lock_hook_maintenance(directory)?;
    crate::private_storage::open_root(directory).map_err(|error| error.to_string())?;
    let hook = directory.join(PREPARE_COMMIT_MSG);
    if fs::symlink_metadata(&hook).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(format!(
            "AFT Git hook {} is not a regular file",
            hook.display()
        ));
    }
    let script = format!("#!/bin/sh\nhook_name={PREPARE_COMMIT_MSG}\n{HOOK_BOUNDED_PROBE}{PREPARE_COMMIT_MSG_PRE_DISPATCH}exit 0\n");
    write_hook_if_changed(&hook, script.as_bytes())
}

/// Remove inherited governance markers from THIS PROCESS's environment.
///
/// A daemon is the injector of these markers, never a consumer: when an agent
/// whose own environment was governed by an outer daemon spawns a nested aft
/// process (test harnesses, tooling, warmup), the inherited markers would leak
/// into every child this process spawns regardless of this process's own
/// configuration gates. Called once at server startup, before threads spawn;
/// the gh-shim invocation path (which legitimately reads the shims marker)
/// dispatches before this runs.
pub fn scrub_inherited_process_markers() {
    std::env::remove_var(managed_chat::ENV);
    #[cfg(unix)]
    worker_shell::scrub_inherited_path();
    if let Some(stale) = crate::environment::non_empty_os_var(GH_SHIMS_DIR_ENV).map(PathBuf::from) {
        if let Some(inherited) = std::env::var_os("PATH") {
            let cleaned: Vec<_> = std::env::split_paths(&inherited)
                .filter(|entry| entry != &stale)
                .collect();
            if let Ok(path) = std::env::join_paths(cleaned) {
                std::env::set_var("PATH", path);
            }
        }
        std::env::remove_var(GH_SHIMS_DIR_ENV);
    }
    std::env::remove_var(GIT_CO_AUTHOR_ENV);
    std::env::remove_var(GIT_CO_AUTHOR_LINE_ENV);
    std::env::remove_var(CONFIGURED_HOOK_ENV);
    std::env::remove_var(GH_SHIM_BINARY_ENV);
    std::env::remove_var(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV);
    std::env::remove_var(crate::gh_shim::automatic::AUTOMATIC_ENV);
    std::env::remove_var(crate::gh_shim::automatic::CONNECTION_FILE_ENV);
    std::env::remove_var(crate::gh_shim::automatic::STATE_DIR_ENV);
    std::env::remove_var(crate::gh_shim::automatic::UNWRITTEN_ENV);
    let original: HashMap<String, OsString> = std::env::vars_os()
        .filter_map(|(key, value)| {
            key.into_string()
                .ok()
                .filter(|key| is_git_config_env(key))
                .map(|key| (key, value))
        })
        .collect();
    let mut cleaned = original.clone();
    remove_managed_git_config(&mut cleaned, &crate::storage_path::storage_dir(None));
    for key in original.keys() {
        if !cleaned.contains_key(key) {
            std::env::remove_var(key);
        }
    }
    for (key, value) in cleaned {
        if original.get(&key) != Some(&value) {
            std::env::set_var(key, value);
        }
    }
}

/// Add the worker-only shims before the environment is approved for execution outside the sandbox.
#[doc(hidden)]
pub fn inject_worker_host_shims(
    storage_root: &Path,
    environment: &mut HashMap<String, String>,
) -> Result<(), String> {
    // Windows has no native `yes`; the Unix shims are not installed there.
    #[cfg(unix)]
    worker_shell::install(storage_root)?.prepend_path(environment)?;
    #[cfg(not(unix))]
    let _ = (storage_root, environment);
    Ok(())
}

/// True for environment variables reserved for subc's supervised-spawn
/// identity. Tool children are not the module process and must never inherit
/// present or future members of this credential family.
pub(crate) fn is_subc_credential_env_key(key: &str) -> bool {
    #[cfg(windows)]
    {
        key.as_bytes()
            .get(..SUBC_CREDENTIAL_ENV_PREFIX.len())
            .is_some_and(|prefix| {
                prefix.eq_ignore_ascii_case(SUBC_CREDENTIAL_ENV_PREFIX.as_bytes())
            })
    }
    #[cfg(not(windows))]
    {
        key.starts_with(SUBC_CREDENTIAL_ENV_PREFIX)
    }
}

/// Settings that travel to the launcher in a command's environment. The
/// launcher acts on them, and the command itself never sees them.
pub(crate) fn is_launch_control(key: &str) -> bool {
    key == crate::privacy_spawn::CONTROL_ENV || key == crate::give_way::CONTROL_ENV
}

/// Apply request overrides to a non-PTY child and remove subc credentials from
/// both the inherited process environment and explicit command overrides.
#[doc(hidden)]
pub fn apply_to_command(command: &mut Command, environment: &HashMap<String, String>) {
    // A ticket in this process's own environment belongs to whatever command
    // started this process, never to the child. The child gets a ticket only
    // when its request environment carries one issued for it.
    for key in crate::gh_shim_worker_broker::CHILD_KEYS {
        if !environment.contains_key(key) {
            command.env_remove(key);
        }
    }
    #[cfg(test)]
    for key in
        crate::test_env::secret_named_environment_keys(crate::log_redact::is_secret_environment_key)
    {
        command.env_remove(key);
    }
    command.envs(environment);
    if !environment.contains_key(managed_chat::ENV) {
        command.env_remove(managed_chat::ENV);
    }
    command.env_remove(crate::shell_env_provider::REMOVALS_ENV);
    for name in crate::shell_env_provider::removals(environment) {
        command.env_remove(name);
    }
    command.env_remove(crate::privacy_spawn::CONTROL_ENV);
    command.env_remove(crate::give_way::CONTROL_ENV);

    let mut credential_keys = std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| key.to_str().is_some_and(is_subc_credential_env_key))
        .collect::<Vec<_>>();
    credential_keys.extend(
        command
            .get_envs()
            .map(|(key, _)| key.to_os_string())
            .filter(|key| key.to_str().is_some_and(is_subc_credential_env_key)),
    );
    for key in credential_keys {
        command.env_remove(key);
    }
}

/// Remove subc credentials from portable-pty's complete environment snapshot.
/// CommandBuilder materializes the process environment when it is constructed,
/// so filtering the builder covers Unix exec and Windows CreateProcess alike.
pub(crate) fn scrub_pty_command(
    command: &mut portable_pty::CommandBuilder,
    environment: Option<&HashMap<String, String>>,
) {
    command.env_remove(managed_chat::ENV);
    if let Some(value) = environment.and_then(|env| env.get(managed_chat::ENV)) {
        command.env(managed_chat::ENV, value);
    }
    command.env_remove(crate::privacy_spawn::CONTROL_ENV);
    command.env_remove(crate::give_way::CONTROL_ENV);
    for key in crate::gh_shim_worker_broker::CHILD_KEYS {
        command.env_remove(key);
    }
    let mut credential_keys = std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| key.to_str().is_some_and(is_subc_credential_env_key))
        .collect::<Vec<_>>();
    credential_keys.extend(
        command
            .iter_full_env_as_str()
            .map(|(key, _)| OsString::from(key))
            .filter(|key| key.to_str().is_some_and(is_subc_credential_env_key)),
    );
    credential_keys.extend(SUBC_IDENTITY_ENV_KEYS.map(OsString::from));
    for key in credential_keys {
        command.env_remove(key);
    }
}

fn scrub_shim_launch_environment(environment: &mut HashMap<String, String>) {
    for key in crate::gh_shim_worker_broker::CHILD_KEYS {
        environment.remove(key);
    }
}

/// Add governance to one child environment. This is the single seam used
/// before foreground, background, sandboxed, and PTY launch planning.
///
/// `gh_shim_ticket` is the per-command ticket from [`crate::gh_shim_ticket`]
/// that lets this child's `gh` shim ask the daemon to relay a bot write for
/// the session that spawned it. An inherited ticket is always removed first, so
/// a child never speaks with a ticket that was issued to some other command.
pub fn inject(
    config: &Config,
    storage_root: &Path,
    environment: &mut HashMap<String, String>,
    gh_shim_ticket: Option<&str>,
) -> Result<(), String> {
    // The module uses these launch-identity variables to authenticate its own
    // daemon connection. Remove them only from the child snapshot so the module
    // process retains the credentials it needs.
    environment.retain(|key, _| !is_subc_credential_env_key(key));
    if cfg!(windows) {
        use_one_path_name(environment);
    }
    // Without a path of its own, the child would inherit the one that AFT was
    // started with, even after the person changed it.
    if let Some(path) = crate::effective_path::changed_path() {
        environment
            .entry("PATH".to_string())
            .or_insert_with(|| path.to_string_lossy().into_owned());
    }
    remove_dead_pin_paths(environment);
    // These controls belong to the pinned config, never a caller or outer daemon.
    crate::give_way::set_requested(
        environment,
        config.bash.priority == crate::config::CommandPriority::Low,
    );
    environment.remove(crate::privacy_spawn::CONTROL_ENV);
    if config.bash.disclaim_privacy {
        environment.insert(crate::privacy_spawn::CONTROL_ENV.to_owned(), "1".to_owned());
    }

    let gh_enabled = config.github.shim;
    let worker = crate::sandbox_spawn::worker_jail_active();
    // Without a setting, a main agent's shell gets the shim once a bot is known.
    let automatic = !worker && crate::gh_shim::automatic::in_the_way(&config.github);
    let use_shim = gh_enabled || automatic || worker;
    scrub_shim_launch_environment(environment);
    if gh_enabled {
        crate::gh_shim::switched_on::note_launch();
    }
    environment.remove(crate::gh_shim_paths::GH_SHIM_WORKER_ENV);
    if worker {
        environment.insert(
            crate::gh_shim_paths::GH_SHIM_WORKER_ENV.to_string(),
            "1".to_string(),
        );
    }
    environment.remove(crate::gh_shim_paths::GH_SHIM_TICKET_ENV);
    if (gh_enabled || automatic) && !worker {
        if let Some(ticket) = gh_shim_ticket {
            environment.insert(
                crate::gh_shim_paths::GH_SHIM_TICKET_ENV.to_string(),
                ticket.to_string(),
            );
        }
    }
    let co_author_enabled = config.git.co_author != "off";
    environment.remove(GIT_CO_AUTHOR_LINE_ENV);
    environment.remove(GH_SHIM_BINARY_ENV);

    // The inherited environment may already carry governance markers injected
    // by an outer daemon. Strip those markers unless this launch itself needs
    // them, so a main-agent opt-out keeps the managed shim off its PATH.
    // Only self-identifying values are removed - user-owned GIT_CONFIG_* is
    // untouched unless it provably points at an AFT-generated hooks dir.
    // The enable marker must describe this daemon's resolved config, never an
    // outer daemon's. Workers use their own marker and jail canary instead.
    environment.remove(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV);
    environment.remove(crate::gh_shim::automatic::AUTOMATIC_ENV);
    environment.remove(crate::gh_shim::automatic::CONNECTION_FILE_ENV);
    environment.remove(crate::gh_shim::automatic::STATE_DIR_ENV);
    environment.remove(crate::gh_shim::automatic::UNWRITTEN_ENV);
    if !use_shim {
        if let Some(stale_shims) = environment.remove(GH_SHIMS_DIR_ENV) {
            if let Some(inherited) = environment.get("PATH").map(OsString::from) {
                let stale = PathBuf::from(&stale_shims);
                let cleaned: Vec<_> = std::env::split_paths(&inherited)
                    .filter(|entry| entry != &stale)
                    .collect();
                if let Ok(path) = std::env::join_paths(cleaned) {
                    environment.insert("PATH".to_string(), path.to_string_lossy().into_owned());
                }
            }
        }
    }
    if !co_author_enabled {
        environment.remove(GIT_CO_AUTHOR_ENV);
        environment.remove(CONFIGURED_HOOK_ENV);
        remove_managed_git_config(environment, storage_root);
    }
    if !use_shim && !co_author_enabled {
        return Ok(());
    }

    // Hooks and shims can invoke the AFT binary after the daemon's configure
    // request has completed. PROPAGATE an explicit storage override so those
    // child commands stay in the same storage universe - but never ORIGINATE
    // one: injecting the default-resolved shared root as an explicit env var
    // outranks XDG-based isolation in every nested process (field incident:
    // the daemon injected the real shared root into agent bash lanes, and 41
    // test-suite fixtures that isolate via HOME/XDG resolved the production
    // store). Children that resolve storage by default reach the same root
    // anyway; explicitness is only preserved, never minted.
    if let Some(explicit) = crate::environment::non_empty_os_var(STORAGE_DIR_ENV) {
        environment.insert(
            STORAGE_DIR_ENV.to_string(),
            explicit.to_string_lossy().into_owned(),
        );
    }
    // Preserve an explicitly selected gh-shim state directory for hooks and
    // nested AFT children, but never mint one from the operator's default.
    if let Some(explicit) = crate::environment::non_empty_os_var(GH_SHIM_STATE_DIR_ENV) {
        environment.insert(
            GH_SHIM_STATE_DIR_ENV.to_string(),
            explicit.to_string_lossy().into_owned(),
        );
    }
    if use_shim {
        maintain(config, storage_root)?;
    } else {
        ensure_git_hooks(storage_root)?;
    }

    if use_shim {
        let shims_dir = crate::pinned_executable::shims_dir(storage_root);
        let inherited = environment
            .get("PATH")
            .map(OsString::from)
            .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
        let mut entries = vec![shims_dir.clone()];
        entries.extend(std::env::split_paths(&inherited).filter(|entry| entry != &shims_dir));
        let path = std::env::join_paths(entries)
            .map_err(|error| format!("failed to construct governed child PATH: {error}"))?;
        environment.insert("PATH".to_string(), path.to_string_lossy().into_owned());
        environment.insert(
            GH_SHIMS_DIR_ENV.to_string(),
            shims_dir.to_string_lossy().into_owned(),
        );
        if gh_enabled {
            environment.insert(
                crate::gh_shim_paths::GH_SHIM_ENABLED_ENV.to_string(),
                "1".to_string(),
            );
        }
        if automatic {
            for (name, value) in crate::gh_shim::automatic::shell_environment() {
                environment.insert(name.to_string(), value);
            }
        }
    }

    if co_author_enabled {
        let configured = git_hook_version::supports_configured_hooks(environment);
        select_managed_git_config(environment, storage_root, configured);
        environment.insert(GIT_CO_AUTHOR_ENV.to_string(), config.git.co_author.clone());
        if config.git.co_author == "auto" {
            if let Some(line) = COAUTHOR_LOOKUP.get().and_then(|lookup| lookup()) {
                environment.insert(GIT_CO_AUTHOR_LINE_ENV.to_owned(), line);
            }
        }
    }

    Ok(())
}

/// Windows ignores case in variable names, and its own spelling is `Path`. With
/// both spellings in the map, chance would decide whether a child gets the shim
/// or the `PATH` without it.
fn use_one_path_name(environment: &mut HashMap<String, String>) {
    let others: Vec<_> = environment
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("PATH") && *name != "PATH")
        .cloned()
        .collect();
    for name in others {
        let value = environment.remove(&name).unwrap_or_default();
        environment.entry("PATH".to_string()).or_insert(value);
    }
}

fn remove_dead_pin_paths(environment: &mut HashMap<String, String>) {
    // Inherited client PATHs and the cached effective PATH can both contain
    // prefixes from earlier daemons. Exact deduplication of the new prefix
    // cannot remove those differently named, now-deleted pin directories.
    let inherited = environment
        .get("PATH")
        .map(OsString::from)
        .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
    let entries: Vec<_> = std::env::split_paths(&inherited).collect();
    let cleaned: Vec<_> = entries
        .iter()
        .filter(|entry| !crate::pinned_executable::is_dead_pin_path(entry))
        .collect();
    if cleaned.len() != entries.len() {
        if let Ok(path) = std::env::join_paths(cleaned) {
            environment.insert("PATH".to_string(), path.to_string_lossy().into_owned());
        }
    }
}

pub fn shim_binary(config: &Config) -> Result<PathBuf, String> {
    let binary = match config.gh_shim.binary_path.as_ref() {
        Some(path) => path.clone(),
        None => crate::pinned_executable::path()
            .map_err(|error| format!("failed to resolve the running AFT binary: {error}"))?,
    };
    if !binary.is_absolute() {
        return Err(format!(
            "gh_shim.binary_path must be absolute: {}",
            binary.display()
        ));
    }
    Ok(binary)
}

/// Refuse a shim candidate that lives inside the managed shims directory.
///
/// A pin pointing at the shims dir's own image is self-referential: maintain()
/// then always finds the link "consistent" with its candidate and the image
/// can only go stale — no version comparison can ever trigger a refresh. The
/// 2026-08-27 incident: a frozen Aug-25 copy refused the production-signed
/// manifest fleet-wide while every validity probe kept passing (a liveness
/// answer to a freshness question). Pins must reference a path something
/// external refreshes — the deploy path a placement updates, or no pin at all
/// so the running binary is the candidate.
fn reject_self_referential_pin(binary: &Path, shims_dir: &Path) -> Result<(), String> {
    let canonical_binary = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let canonical_dir = shims_dir
        .canonicalize()
        .unwrap_or_else(|_| shims_dir.to_path_buf());
    if canonical_binary.starts_with(&canonical_dir) {
        return Err(format!(
            "gh_shim.binary_path points inside the managed shims directory ({}); a self-referential pin freezes the shim forever - point it at the deploy path a placement refreshes (e.g. ~/.local/share/cortexkit/bin/ck-aft) or remove it to track the running binary",
            binary.display()
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ShimProbeCacheKey {
    path: PathBuf,
    modified: Option<Duration>,
    size: u64,
}

#[derive(serde::Deserialize)]
struct ShimSelfReport {
    shim_version: String,
    gh_routing_schema_floor: u64,
}

static SHIM_PROBE_CACHE: OnceLock<Mutex<HashMap<ShimProbeCacheKey, Result<(), String>>>> =
    OnceLock::new();

/// Verify behavior rather than executable names: installation may point at a
/// renamed AFT image, while a process that merely resembles one must not become
/// the agent child's `gh` command.
fn probe_gh_shim_binary(binary: &Path) -> Result<(), String> {
    let metadata =
        fs::metadata(binary).map_err(|error| format!("could not stat candidate: {error}"))?;
    let key = ShimProbeCacheKey {
        path: binary.to_path_buf(),
        modified: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok()),
        size: metadata.len(),
    };
    let cache = SHIM_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return cached;
    }

    let result = probe_gh_shim_binary_uncached(binary);
    if result.is_ok() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, result.clone());
    }
    result
}

fn probe_gh_shim_binary_uncached(binary: &Path) -> Result<(), String> {
    probe_gh_shim_binary_with_recovery(binary, probe_gh_shim_binary_with_budget)
}

const SHIM_PROBE_BUDGET: Duration = Duration::from_secs(2);
/// Largest `--shim-version` report the probe reads.
const SHIM_REPORT_MAX_BYTES: u64 = 64 * 1024;
const SHIM_WARMUP_BUDGET: Duration = Duration::from_secs(30);

#[derive(Debug)]
enum ShimProbeFailure {
    TimedOut,
    Rejected(String),
}

impl From<String> for ShimProbeFailure {
    fn from(reason: String) -> Self {
        Self::Rejected(reason)
    }
}

impl std::fmt::Display for ShimProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("--shim-version probe exceeded its deadline"),
            Self::Rejected(reason) => f.write_str(reason),
        }
    }
}

fn probe_gh_shim_binary_with_recovery(
    binary: &Path,
    mut probe: impl FnMut(&Path, Duration) -> Result<(), ShimProbeFailure>,
) -> Result<(), String> {
    match probe(binary, SHIM_PROBE_BUDGET) {
        Err(ShimProbeFailure::TimedOut) => {
            // A freshly placed image can exceed the probe deadline on its first
            // macOS exec. Pay that cost once, then require the normal 2s probe.
            probe(binary, SHIM_WARMUP_BUDGET)
                .map_err(|error| format!("shim warm-up failed: {error}"))?;
            probe(binary, SHIM_PROBE_BUDGET).map_err(|error| error.to_string())
        }
        result => result.map_err(|error| error.to_string()),
    }
}

/// Under the name `gh` the program is the shim and takes only `gh` arguments.
fn shim_version_arguments(binary: &Path) -> &'static [&'static str] {
    if crate::gh_shim_paths::is_gh_entry(binary.as_os_str()) {
        &["--shim-version"]
    } else {
        &["gh-shim", "--shim-version"]
    }
}

fn probe_gh_shim_binary_with_budget(
    binary: &Path,
    budget: Duration,
) -> Result<(), ShimProbeFailure> {
    use std::io::{Read, Seek};
    use std::process::Stdio;
    struct ProbeOutput(PathBuf);
    impl Drop for ProbeOutput {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|error| error.to_string())?;
    let output_path = std::env::temp_dir().join(format!(
        "aft-shim-probe-{:032x}",
        u128::from_le_bytes(random)
    ));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut stdout = options
        .open(&output_path)
        .map_err(|error| format!("could not create shim probe output: {error}"))?;
    let _output_cleanup = ProbeOutput(output_path);
    let mut command = Command::new(binary);
    command
        .env_clear()
        .args(shim_version_arguments(binary))
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(|error| error.to_string())?)
        .stderr(Stdio::null());
    #[cfg(windows)]
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn_locked()
        .map_err(|error| format!("could not execute --shim-version probe: {error}"))?;
    let deadline = Instant::now() + budget;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                #[cfg(unix)]
                // SAFETY: the child was spawned into a new process group whose
                // id is its pid; no unrelated process shares that group.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(match result {
                    Err(error) => ShimProbeFailure::Rejected(format!(
                        "could not wait for --shim-version probe: {error}"
                    )),
                    _ => ShimProbeFailure::TimedOut,
                });
            }
        }
    };
    if !status.success() {
        return Err(format!("--shim-version probe exited with {status}").into());
    }
    stdout.rewind().map_err(|error| error.to_string())?;
    // The report is a small JSON object; refuse anything larger from its size
    // instead of reading it, and never read past the budget.
    let reported = stdout.metadata().map_err(|error| error.to_string())?.len();
    if reported > SHIM_REPORT_MAX_BYTES {
        return Err(format!(
            "--shim-version probe report exceeds {SHIM_REPORT_MAX_BYTES} bytes ({reported} bytes)"
        )
        .into());
    }
    let mut bytes = Vec::new();
    stdout
        .take(SHIM_REPORT_MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let report: ShimSelfReport = serde_json::from_slice(&bytes)
        .map_err(|error| format!("--shim-version probe emitted invalid JSON: {error}"))?;
    if report.shim_version.is_empty() || report.gh_routing_schema_floor == 0 {
        return Err("--shim-version probe omitted required shim identity fields"
            .to_string()
            .into());
    }
    Ok(())
}

#[cfg(unix)]
fn existing_gh_entry_is_valid(shims_dir: &Path) -> bool {
    let entry = shims_dir.join("gh");
    let binary = match fs::read_link(&entry) {
        Ok(target) if target.is_absolute() => target,
        Ok(target) => shims_dir.join(target),
        Err(_) => entry,
    };
    probe_gh_shim_binary(&binary).is_ok()
}

#[cfg(windows)]
fn existing_gh_entry_is_valid(shims_dir: &Path) -> bool {
    windows_gh_entry::verified_program(shims_dir)
        .is_some_and(|program| probe_gh_shim_binary(&program).is_ok())
}

#[cfg(not(any(unix, windows)))]
fn existing_gh_entry_is_valid(_shims_dir: &Path) -> bool {
    false
}

fn lock_hook_maintenance(hooks_dir: &Path) -> Result<crate::fs_lock::AdvisoryLockGuard, String> {
    let root = hooks_dir
        .parent()
        .ok_or_else(|| "Git hooks directory has no parent".to_string())?;
    crate::private_storage::open_root(root).map_err(|error| error.to_string())?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    // Keep the lock inode in place: unlinking it would let a later process
    // acquire a different lock while an earlier maintenance transaction runs.
    let lock = options
        .open(root.join(".maintenance.lock"))
        .map_err(|error| error.to_string())?;
    lock.lock()
        .map_err(|error| format!("failed to lock Git hook maintenance: {error}"))?;
    Ok(crate::fs_lock::AdvisoryLockGuard::from_locked_file(lock))
}

fn ensure_managed_git_hooks(hooks_dir: &Path) -> Result<(), String> {
    let _maintenance = lock_hook_maintenance(hooks_dir)?;
    let expected = &managed_git_hook_set().hooks;
    if fs::symlink_metadata(hooks_dir).is_err() {
        install_managed_git_hook_set(hooks_dir, expected)?;
    }
    crate::private_storage::tighten_open_dir(hooks_dir.parent().unwrap_or(hooks_dir), hooks_dir);
    // The directory is shared by every storage root, so verify it before each
    // child launch: tampering in one place would otherwise reach every agent.
    // An intact set costs only reads here; nothing is rewritten or re-chmodded.
    quarantine_foreign_hook_entries(hooks_dir, expected)?;
    for (name, contents) in expected {
        write_hook_if_changed(&hooks_dir.join(name), contents.as_bytes())?;
    }
    if let Some(root) = hooks_dir.parent() {
        let report = refresh_legacy_git_hooks(root, Duration::from_secs(2))?;
        if report.bounded {
            // An unvisited directory may still contain the unguarded resolver.
            // Do not launch a child whose worktree chain could enter that code.
            return Err(format!(
                "AFT Git hooks refresh was bounded after {} cache entries; retry refresh or remove unused AFT hook cache directories in {}",
                report.entries_examined, root.display()
            ));
        }
    }
    Ok(())
}

const LEGACY_HOOK_DIRECTORY_SCAN_LIMIT: usize = 256;
const LEGACY_HOOK_MAX_BYTES: u64 = 64 * 1024;
const LEGACY_HOOK_STATE_FILE: &str = ".legacy-refresh.json";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct LegacyHookState {
    version: u32,
    dispatcher_key: String,
    directories: HashMap<String, LegacyDirectoryState>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct LegacyDirectoryState {
    stamp: Option<String>,
    // Keep per-hook progress only while a directory is incomplete. Completed
    // directories need just one digest of their metadata, not their contents.
    hooks: HashMap<String, String>,
}

fn read_legacy_hook_state(root: &Path) -> LegacyHookState {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let state = (|| {
        let mut file = options.open(root.join(LEGACY_HOOK_STATE_FILE)).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        serde_json::from_slice::<LegacyHookState>(&bytes).ok()
    })();
    state
        .filter(|state| state.version == 1 && state.dispatcher_key == managed_git_hook_set().key)
        .unwrap_or_else(|| LegacyHookState {
            version: 1,
            dispatcher_key: managed_git_hook_set().key.clone(),
            directories: HashMap::new(),
        })
}

fn legacy_path_stamp(path: &Path) -> Result<String, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok("missing".into()),
        Err(error) => {
            return Err(format!(
                "failed to inspect old AFT hook {}: {error}",
                path.display()
            ))
        }
    };
    let modified = metadata.modified().map_err(|error| {
        format!(
            "failed to inspect old AFT hook timestamp {}: {error}",
            path.display()
        )
    })?;
    let mut hash = blake3::Hasher::new();
    hash.update(&metadata.len().to_le_bytes());
    hash.update(format!("{modified:?}").as_bytes());
    hash.update(&[
        u8::from(metadata.is_file()),
        u8::from(metadata.is_dir()),
        u8::from(metadata.file_type().is_symlink()),
    ]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Inode and ctime also invalidate same-size replacements and writes
        // whose mtime was restored by the writer.
        hash.update(&metadata.dev().to_le_bytes());
        hash.update(&metadata.ino().to_le_bytes());
        hash.update(&metadata.ctime().to_le_bytes());
        hash.update(&metadata.ctime_nsec().to_le_bytes());
        hash.update(&metadata.mode().to_le_bytes());
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn legacy_directory_stamps(directory: &Path) -> Result<(String, Vec<String>), String> {
    let mut hash = blake3::Hasher::new();
    hash.update(legacy_path_stamp(directory)?.as_bytes());
    let mut stamps = Vec::with_capacity(MANAGED_GIT_HOOK_NAMES.len());
    for (name, _) in &managed_git_hook_set().hooks {
        let stamp = legacy_path_stamp(&directory.join(name))?;
        hash.update(stamp.as_bytes());
        stamps.push(stamp);
    }
    Ok((hash.finalize().to_hex().to_string(), stamps))
}
const MANAGED_HOOK_HEADER: &[u8] = b"#!/bin/sh\n# AFT selects this hook through the agent child's environment. It does not alter\n# the repository or the user's Git configuration.\n";

#[derive(Debug, Default)]
struct LegacyHookRefresh {
    entries_examined: usize,
    hooks_examined: usize,
    rewritten: usize,
    bounded: bool,
    verification_time: Duration,
}

/// Upgrade only recognizable AFT dispatchers in old content-keyed directories.
/// Their paths can outlive a version in a worktree manager's recorded hook chain;
/// leaving stale scripts there would make a current dispatcher reenter old code.
fn refresh_legacy_git_hooks(root: &Path, budget: Duration) -> Result<LegacyHookRefresh, String> {
    refresh_legacy_git_hooks_until(root, |report| report.verification_time >= budget)
}

fn refresh_legacy_git_hooks_until(
    root: &Path,
    mut expired: impl FnMut(&LegacyHookRefresh) -> bool,
) -> Result<LegacyHookRefresh, String> {
    use std::io::Read;

    let entries = fs::read_dir(root).map_err(|error| {
        format!(
            "failed to scan AFT Git hooks cache {}: {error}",
            root.display()
        )
    })?;
    let mut report = LegacyHookRefresh::default();
    let mut state = read_legacy_hook_state(root);
    let mut state_changed = false;
    let mut keyed_directories = 0usize;
    let mut seen = HashSet::new();
    // Cap unverified directories inside the iterator, before reading hooks.
    // Charge the time budget only for verifying new or changed directories;
    // listing and statting known-good directories cannot justify a refusal.
    let refreshed = (|| -> Result<(), String> {
        for entry in entries {
            report.entries_examined += 1;
            let entry =
                entry.map_err(|error| format!("failed to read AFT hooks cache entry: {error}"))?;
            let name = entry.file_name();
            let keyed = name.to_str().is_some_and(|name| {
                name.len() == GIT_HOOK_SET_KEY_LEN
                    && name.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            if !keyed || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = name.to_str().unwrap().to_owned();
            seen.insert(name.clone());
            let directory = entry.path();
            let (directory_stamp, mut hook_stamps) = legacy_directory_stamps(&directory)?;
            if state
                .directories
                .get(&name)
                .is_some_and(|record| record.stamp.as_ref() == Some(&directory_stamp))
            {
                continue;
            }
            if keyed_directories == LEGACY_HOOK_DIRECTORY_SCAN_LIMIT || expired(&report) {
                report.bounded = true;
                break;
            }
            keyed_directories += 1;
            let previous_time = report.verification_time;
            let started = Instant::now();
            let record = state.directories.entry(name).or_default();
            record.stamp = None;
            state_changed = true;
            for ((hook_name, contents), stamp) in
                managed_git_hook_set().hooks.iter().zip(&mut hook_stamps)
            {
                if record.hooks.get(*hook_name) == Some(stamp) {
                    continue;
                }
                report.verification_time = previous_time + started.elapsed();
                if expired(&report) {
                    report.bounded = true;
                    break;
                }
                let hook = directory.join(hook_name);
                if stamp == "missing" {
                    record.hooks.insert((*hook_name).into(), stamp.clone());
                    continue;
                }
                let metadata = fs::symlink_metadata(&hook).map_err(|error| {
                    format!("failed to inspect old AFT hook {}: {error}", hook.display())
                })?;
                if !metadata.is_file() {
                    record.hooks.insert((*hook_name).into(), stamp.clone());
                    continue;
                }
                let mut options = fs::OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW);
                }
                let file = options.open(&hook).map_err(|error| {
                    format!("failed to open old AFT hook {}: {error}", hook.display())
                })?;
                let mut existing = Vec::new();
                file.take(LEGACY_HOOK_MAX_BYTES)
                    .read_to_end(&mut existing)
                    .map_err(|error| {
                        format!("failed to read old AFT hook {}: {error}", hook.display())
                    })?;
                report.hooks_examined += 1;
                if legacy_path_stamp(&hook)? != *stamp {
                    return Err(format!(
                        "old AFT hook changed during verification: {}",
                        hook.display()
                    ));
                }
                if existing.starts_with(MANAGED_HOOK_HEADER) && existing != contents.as_bytes() {
                    replace_legacy_hook(&hook, contents.as_bytes(), metadata.permissions())?;
                    *stamp = legacy_path_stamp(&hook)?;
                    report.rewritten += 1;
                    crate::slog_info!(
                        "agent_child_env: upgraded legacy AFT Git hook {}",
                        hook.display()
                    );
                }
                record.hooks.insert((*hook_name).into(), stamp.clone());
            }
            report.verification_time = previous_time + started.elapsed();
            if report.bounded {
                break;
            }
            let (final_stamp, final_hook_stamps) = legacy_directory_stamps(&directory)?;
            if final_hook_stamps != hook_stamps {
                return Err(format!(
                    "old AFT hooks changed during verification: {}",
                    directory.display()
                ));
            }
            record.stamp = Some(final_stamp);
            record.hooks.clear();
        }
        Ok(())
    })();
    if refreshed.is_ok() && !report.bounded {
        let previous = state.directories.len();
        state.directories.retain(|name, _| seen.contains(name));
        state_changed |= previous != state.directories.len();
    }
    // Save verified hook stamps even after a budget or I/O failure, so the next
    // launch resumes unfinished directories without rereading verified hooks.
    // The maintenance lock covers the read/modify/atomic-rename transaction.
    if state_changed {
        let bytes = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
        install_managed_file(&root.join(LEGACY_HOOK_STATE_FILE), &bytes, false)?;
    }
    refreshed?;
    // This refresh runs before every child launch with co-authorship on, so
    // a refresh that changed nothing is routine and logged at debug level.
    if report.rewritten > 0 || report.bounded {
        crate::slog_info!(
            "agent_child_env: Git hooks refresh {}: entries_examined={} hooks_examined={} rewritten={} bounded={}",
            root.display(), report.entries_examined, report.hooks_examined, report.rewritten, report.bounded
        );
    } else {
        crate::slog_debug!(
            "agent_child_env: Git hooks refresh {}: entries_examined={} hooks_examined={} rewritten={} bounded={}",
            root.display(), report.entries_examined, report.hooks_examined, report.rewritten, report.bounded
        );
    }
    Ok(report)
}

fn replace_legacy_hook(
    path: &Path,
    bytes: &[u8],
    permissions: fs::Permissions,
) -> Result<(), String> {
    use std::io::Write;
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        let _ = permissions;
        fs::Permissions::from_mode(crate::private_storage::DIR_MODE)
    };

    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = path.with_file_name(format!(
        ".{}.refresh-{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let replaced = (|| {
        let mut file = crate::private_storage::executable_options()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.set_permissions(permissions)?;
        drop(file);
        // rename replaces an existing regular file atomically, including on
        // Windows. Publish owner-only executables on Unix; retain Windows ACLs.
        fs::rename(&temporary, path)
    })();
    if let Err(error) = replaced {
        let _ = fs::remove_file(&temporary);
        return Err(format!(
            "failed to refresh legacy AFT hook {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

/// Create a complete hook set in one step: fill a private staging directory
/// beside the destination, then rename the whole directory into place. A
/// concurrent process (or test) therefore either sees no directory or a full
/// set of executable dispatchers, never a partly written one.
fn install_managed_git_hook_set(
    hooks_dir: &Path,
    expected: &[(&'static str, String)],
) -> Result<(), String> {
    let parent = hooks_dir.parent().ok_or_else(|| {
        format!(
            "child Git hooks directory has no parent: {}",
            hooks_dir.display()
        )
    })?;
    crate::private_storage::open_root(parent).map_err(|error| {
        format!(
            "failed to create child Git hooks directory {}: {error}",
            parent.display()
        )
    })?;
    // Threads of one process can install at once and the clock may not tick
    // between them, so a per-process counter keeps every staging name unique.
    static STAGING_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staging = parent.join(format!(
        ".staging-{}-{}-{}-{}",
        hooks_dir.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        STAGING_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let populated = (|| {
        crate::private_storage::create_dir(&staging).map_err(|error| {
            format!(
                "failed to create Git hooks staging directory {}: {error}",
                staging.display()
            )
        })?;
        for (name, contents) in expected {
            let hook = staging.join(name);
            crate::private_storage::write_executable(&hook, contents.as_bytes()).map_err(
                |error| {
                    format!(
                        "failed to write staged Git hook {}: {error}",
                        hook.display()
                    )
                },
            )?;
            #[cfg(unix)]
            set_executable(&hook)?;
        }
        Ok::<(), String>(())
    })();
    let installed = populated.and_then(|()| {
        fs::rename(&staging, hooks_dir).or_else(|error| {
            // Losing the race to another installer is success: the winner
            // renamed an equally complete set into place. Unix reports a
            // non-empty destination and Windows reports an existing one with
            // different error kinds, so check the destination instead.
            if hooks_dir.is_dir() {
                Ok(())
            } else {
                Err(format!(
                    "failed to install Git hooks directory {}: {error}",
                    hooks_dir.display()
                ))
            }
        })
    });
    if fs::symlink_metadata(&staging).is_ok() {
        let _ = fs::remove_dir_all(&staging);
    }
    installed
}

fn quarantine_foreign_hook_entries(
    hooks_dir: &Path,
    expected: &[(&'static str, String)],
) -> Result<(), String> {
    let mut foreign = Vec::new();
    for entry in fs::read_dir(hooks_dir).map_err(|error| {
        format!(
            "failed to inspect AFT-owned Git hooks directory {}: {error}",
            hooks_dir.display()
        )
    })? {
        let entry = entry.map_err(|error| {
            format!(
                "failed to inspect an entry in AFT-owned Git hooks directory {}: {error}",
                hooks_dir.display()
            )
        })?;
        let path = entry.path();
        let name = entry.file_name();
        let is_quarantine_dir = name == GIT_HOOKS_QUARANTINE_DIR_NAME
            && fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.file_type().is_dir() && !metadata.file_type().is_symlink()
            });
        if is_quarantine_dir {
            continue;
        }
        let expected_contents = name
            .to_str()
            .and_then(|name| expected.iter().find(|(expected, _)| *expected == name))
            .map(|(_, contents)| contents.as_bytes());
        let is_expected_file = expected_contents.is_some_and(|contents| {
            fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.file_type().is_file()
                    && !metadata.file_type().is_symlink()
                    && fs::read(&path).is_ok_and(|actual| actual == contents)
            })
        });
        if !is_expected_file {
            foreign.push(path);
        }
    }
    if foreign.is_empty() {
        return Ok(());
    }

    let quarantine = hooks_dir.join(GIT_HOOKS_QUARANTINE_DIR_NAME);
    let mut moved = Vec::new();
    if fs::symlink_metadata(&quarantine)
        .is_ok_and(|metadata| !metadata.file_type().is_dir() || metadata.file_type().is_symlink())
    {
        let staging = hooks_dir.join(format!(
            ".quarantine-stage-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        crate::private_storage::create_dir(&staging).map_err(|error| {
            format!(
                "failed to stage the Git hook quarantine directory {}: {error}",
                staging.display()
            )
        })?;
        let destination_name = quarantine_entry_name(&quarantine, 0);
        fs::rename(&quarantine, staging.join(&destination_name)).map_err(|error| {
            format!(
                "failed to quarantine reserved entry {}: {error}",
                quarantine.display()
            )
        })?;
        fs::rename(&staging, &quarantine).map_err(|error| {
            format!(
                "failed to install Git hook quarantine directory {}: {error}",
                quarantine.display()
            )
        })?;
        moved.push(quarantine.join(destination_name));
        foreign.retain(|path| path != &quarantine);
    } else {
        crate::private_storage::create_dir_all(&quarantine).map_err(|error| {
            format!(
                "failed to create Git hook quarantine directory {}: {error}",
                quarantine.display()
            )
        })?;
    }

    for (index, source) in foreign.into_iter().enumerate() {
        let destination = quarantine.join(quarantine_entry_name(&source, index + 1));
        match fs::rename(&source, &destination) {
            Ok(()) => moved.push(destination),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "failed to quarantine foreign Git hook {} as {}: {error}",
                    source.display(),
                    destination.display()
                ));
            }
        }
    }
    if !moved.is_empty() {
        log_quarantined_hook_entries(hooks_dir, &moved);
    }
    Ok(())
}

fn quarantine_entry_name(source: &Path, index: usize) -> String {
    let original = source
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{timestamp}-{}-{index}-{original}", std::process::id())
}

fn log_quarantined_hook_entries(hooks_dir: &Path, moved: &[PathBuf]) {
    const WINDOW: Duration = Duration::from_secs(60);
    static LAST_WARNING: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    let now = Instant::now();
    let should_log = match LAST_WARNING
        .get_or_init(|| Mutex::new(HashMap::new()))
        .try_lock()
    {
        Ok(mut warnings) => {
            if warnings.len() > 512 {
                warnings.retain(|_, last| now.duration_since(*last) < WINDOW);
            }
            match warnings.get(hooks_dir) {
                Some(last) if now.duration_since(*last) < WINDOW => false,
                _ => {
                    warnings.insert(hooks_dir.to_path_buf(), now);
                    true
                }
            }
        }
        Err(_) => true,
    };
    if !should_log {
        return;
    }

    let destinations = moved
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!(
        "agent_child_env: quarantined foreign content from AFT-owned Git hooks directory {}: {destinations}",
        hooks_dir.display()
    );
    crate::slog_warn!("{message}");
    #[cfg(test)]
    quarantine_test_logs().lock().unwrap().push(message);
}

#[cfg(test)]
fn quarantine_test_logs() -> &'static Mutex<Vec<String>> {
    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOGS.get_or_init(|| Mutex::new(Vec::new()))
}

#[cfg(unix)]
fn gh_entry_staging_path(shims_dir: &Path) -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    shims_dir.join(format!(
        ".gh.tmp.{}.{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

#[cfg(unix)]
fn ensure_gh_entry(shims_dir: &Path, binary: &Path) -> Result<(), String> {
    use std::os::unix::fs::symlink;

    crate::private_storage::open_dir(shims_dir.parent().unwrap_or(shims_dir), shims_dir).map_err(
        |error| {
            format!(
                "failed to create gh shim directory {}: {error}",
                shims_dir.display()
            )
        },
    )?;
    let entry = shims_dir.join("gh");
    if fs::read_link(&entry).ok().as_deref() == Some(binary) {
        return Ok(());
    }
    if entry.is_dir() {
        return Err(format!(
            "cannot replace gh shim entry because it is a directory: {}",
            entry.display()
        ));
    }
    let temporary = gh_entry_staging_path(shims_dir);
    let _ = fs::remove_file(&temporary);
    symlink(binary, &temporary).map_err(|error| {
        format!(
            "failed to create gh shim link {} -> {}: {error}",
            temporary.display(),
            binary.display()
        )
    })?;
    fs::rename(&temporary, &entry).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!(
            "failed to install gh shim link {}: {error}",
            entry.display()
        )
    })
}

#[cfg(windows)]
fn ensure_gh_entry(shims_dir: &Path, binary: &Path) -> Result<(), String> {
    windows_gh_entry::install(shims_dir, binary)
}

#[cfg(not(any(unix, windows)))]
fn ensure_gh_entry(_shims_dir: &Path, _binary: &Path) -> Result<(), String> {
    Err("gh child PATH injection is unsupported on this platform".to_string())
}

#[cfg(not(windows))]
fn refusing_gh_script() -> Vec<u8> {
    use crate::gh_shim_paths::GH_SHIM_VERIFICATION_REFUSAL;
    format!("#!/bin/sh\nprintf '%s\\n' \"{GH_SHIM_VERIFICATION_REFUSAL}\" >&2\nexit 86\n")
        .into_bytes()
}

fn ensure_refusing_gh_entry(shims_dir: &Path) -> Result<(), String> {
    // Keep a command at the front of PATH even when no trusted image is
    // available; removing it would expose the operator's own gh further down.
    #[cfg(not(windows))]
    return install_managed_file(&shims_dir.join("gh"), &refusing_gh_script(), true);
    #[cfg(windows)]
    {
        let own = crate::pinned_executable::path()
            .map_err(|error| format!("failed to resolve the running AFT binary: {error}"))?;
        windows_gh_entry::refuse(shims_dir, &own)
    }
}

/// Repair one dispatcher in an existing hook set. An intact hook is left
/// completely untouched (no write, no chmod), so a verified set never looks
/// like new content to a platform scanner. A replacement is made executable
/// before it is renamed into place, so git never finds a non-executable hook.
fn write_hook_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if fs::read(path).is_ok_and(|existing| existing == bytes) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let executable = fs::metadata(path)
                .is_ok_and(|metadata| metadata.permissions().mode() & 0o777 == 0o700);
            if !executable {
                set_executable(path)?;
            }
        }
        return Ok(());
    }
    install_managed_file(path, bytes, true)
}

/// Replace one managed file through a temporary sibling and a rename, so a
/// reader sees either the old or the new bytes.
fn install_managed_file(path: &Path, bytes: &[u8], executable: bool) -> Result<(), String> {
    install_managed_file_before_publish(path, bytes, executable, || {})
}

fn install_managed_file_before_publish(
    path: &Path,
    bytes: &[u8],
    executable: bool,
    before_publish: impl FnOnce(),
) -> Result<(), String> {
    if path.is_dir() {
        return Err(format!(
            "cannot replace managed child file because it is a directory: {}",
            path.display()
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("managed child file has no parent: {}", path.display()))?;
    crate::private_storage::create_dir_all(parent).map_err(|error| {
        format!(
            "failed to create managed child directory {}: {error}",
            parent.display()
        )
    })?;
    // The hook set is shared by every storage root, so two threads of one
    // process may repair the same file at once; the counter keeps their
    // temporary names apart.
    static TEMPORARY_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = parent.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        TEMPORARY_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write = if executable {
        crate::private_storage::write_executable(&temporary, bytes)
    } else {
        crate::private_storage::write(&temporary, bytes)
    };
    write.map_err(|error| {
        format!(
            "failed to write managed child file {}: {error}",
            temporary.display()
        )
    })?;
    #[cfg(unix)]
    if executable {
        set_executable(&temporary).inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    // `fs::rename` replaces an existing destination file on every platform
    // (on Windows it asks for replace-existing semantics), so readers never
    // observe a missing file. A destination held open without delete sharing
    // makes the rename fail; that error is reported below instead of first
    // deleting the old file and leaving nothing in its place.
    before_publish();
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!(
            "failed to install managed child file {}: {error}",
            path.display()
        )
    })
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            format!(
                "failed to open hook permissions {}: {error}",
                path.display()
            )
        })?;
    file.set_permissions(fs::Permissions::from_mode(crate::private_storage::DIR_MODE))
        .map_err(|error| format!("failed to make hook executable {}: {error}", path.display()))
}

pub use crate::gh_shim_paths::SHIMS_DIR_NAME;
pub(crate) use crate::gh_shim_paths::{GH_SHIMS_DIR_ENV, GH_SHIM_BINARY_ENV};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GitConfig};

    #[test]
    fn windows_path_has_one_name_before_the_shim_is_added() {
        let environment = |names: &[(&str, &str)]| -> HashMap<String, String> {
            names
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        for (names, path) in [
            (
                &[("Path", "inherited"), ("PATHEXT", ".EXE")][..],
                "inherited",
            ),
            (
                &[("Path", "inherited"), ("PATH", "own"), ("PATHEXT", ".EXE")],
                "own",
            ),
        ] {
            let mut environment_map = environment(names);
            use_one_path_name(&mut environment_map);
            assert_eq!(
                environment_map,
                environment(&[("PATH", path), ("PATHEXT", ".EXE")])
            );
        }
    }

    #[test]
    fn child_path_drops_dead_daemon_pins_without_reordering_other_entries() {
        let storage = tempfile::tempdir().unwrap();
        let dead = storage.path().join("run/aft-pinned-100-200/shims");
        let live = storage.path().join("run/aft-pinned-101-201/shims");
        fs::create_dir_all(&live).unwrap();
        let unrelated = storage.path().join("tools/aft-pinned-100-200/shims");
        let ordinary_missing = storage.path().join("missing-tools");
        let mut environment = HashMap::from([(
            "PATH".to_owned(),
            std::env::join_paths([
                unrelated.clone(),
                dead,
                ordinary_missing.clone(),
                live.clone(),
                unrelated.clone(),
            ])
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        )]);
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "off".to_owned();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(
            std::env::split_paths(&OsString::from(&environment["PATH"])).collect::<Vec<_>>(),
            vec![unrelated.clone(), ordinary_missing, live, unrelated],
        );
        let once = environment.clone();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment, once);
    }

    #[cfg(unix)]
    #[test]
    fn enable_marker_follows_the_resolved_shim_setting() {
        let storage = tempfile::tempdir().unwrap();
        let binary = storage.path().join("aft");
        write_self_reporting_shim(&binary);
        let marker = crate::gh_shim_paths::GH_SHIM_ENABLED_ENV;
        let mut config = Config::default();
        config.github.shim = true;
        config.gh_shim.binary_path = Some(binary);
        config.git.co_author = "off".to_owned();
        let mut environment = HashMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment.get(marker).map(String::as_str), Some("1"));

        // An outer daemon's marker must not survive into a child whose own
        // resolved config keeps the shim off its PATH.
        config.github.shim = false;
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert!(!environment.contains_key(marker));
    }

    /// Without a setting, a shell gets the shim only while a bot is known, and
    /// otherwise the very environment it had before.
    #[cfg(unix)]
    #[test]
    fn an_unset_shim_follows_the_connected_bots() {
        use crate::gh_shim::{automatic, live_owners::decide_for_test};
        let _lock = crate::test_env::process_env_lock();
        let storage = tempfile::tempdir().unwrap();
        let state = storage.path().join("state");
        std::fs::create_dir(&state).unwrap();
        struct StateDir(Option<OsString>);
        impl Drop for StateDir {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(GH_SHIM_STATE_DIR_ENV, value),
                    None => std::env::remove_var(GH_SHIM_STATE_DIR_ENV),
                }
            }
        }
        let _state = StateDir(std::env::var_os(GH_SHIM_STATE_DIR_ENV));
        std::env::set_var(GH_SHIM_STATE_DIR_ENV, &state);
        let binary = storage.path().join("aft");
        write_self_reporting_shim(&binary);
        let mut config = Config::default();
        config.gh_shim.binary_path = Some(binary);
        config.git.co_author = "off".to_owned();
        let shell = |config: &Config| {
            let mut environment = HashMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);
            inject(config, storage.path(), &mut environment, Some("ticket")).unwrap();
            environment
        };
        let off = shell(&config);
        assert_eq!(off["PATH"], "/usr/bin");

        config.github.shim_automatic = true;
        let bots = |rows: serde_json::Value| serde_json::json!({"format_version":1,"generation":1,"repositories":rows});
        assert_eq!(shell(&config), off, "nothing is known");
        decide_for_test(&state, Some(&bots(serde_json::json!({}))));
        assert_eq!(shell(&config), off, "no bot is connected");
        assert!(!storage.path().join("shims").exists());

        decide_for_test(&state, Some(&bots(serde_json::json!({"o/r":"agent"}))));
        let on = shell(&config);
        let shims = storage.path().join("shims");
        assert_eq!(on["PATH"], format!("{}:/usr/bin", shims.display()));
        assert_eq!(on[automatic::AUTOMATIC_ENV], "1");
        assert_eq!(on[crate::gh_shim_paths::GH_SHIM_TICKET_ENV], "ticket");
        assert!(!on.contains_key(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV));

        config.github.shim_automatic = false;
        assert_eq!(shell(&config), off, "an explicit off");
        config.github.shim = true;
        let explicit = shell(&config);
        assert_eq!(explicit[crate::gh_shim_paths::GH_SHIM_ENABLED_ENV], "1");
        assert!(!explicit.contains_key(automatic::AUTOMATIC_ENV));
    }

    #[cfg(unix)]
    #[test]
    fn enabled_shim_reinjection_does_not_accumulate_dead_pin_prefixes() {
        let storage = tempfile::tempdir().unwrap();
        let binary = storage.path().join("aft");
        write_self_reporting_shim(&binary);
        let dead = storage.path().join("run/aft-pinned-100-200/shims");
        let mut environment = HashMap::from([
            (
                "PATH".to_owned(),
                std::env::join_paths([
                    dead.clone(),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/bin"),
                ])
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            ),
            (
                GH_SHIMS_DIR_ENV.to_owned(),
                dead.to_string_lossy().into_owned(),
            ),
        ]);
        let mut config = Config::default();
        config.github.shim = true;
        config.gh_shim.binary_path = Some(binary);
        config.git.co_author = "off".to_owned();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(
            std::env::split_paths(&OsString::from(&environment["PATH"])).collect::<Vec<_>>(),
            vec![
                storage.path().join("shims"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin")
            ],
        );
        let once = environment.clone();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment, once);
    }

    #[cfg(unix)]
    #[test]
    fn shell_env_provider_path_keeps_governance_first_and_removes_dead_pins() {
        let storage = tempfile::tempdir().unwrap();
        let binary = storage.path().join("aft");
        write_self_reporting_shim(&binary);
        let tools = storage.path().join("project-node20/bin");
        let dead = storage.path().join("run/aft-pinned-100-200/shims");
        let path = std::env::join_paths([dead, tools.clone(), PathBuf::from("/usr/bin")]).unwrap();
        let export = serde_json::json!({"PATH":path.to_string_lossy()}).to_string();
        let provider = crate::config::ShellEnvProvider {
            kind: crate::config::ShellEnvProviderKind::Custom,
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%s' '{}'", export),
            ]),
            timeout_ms: 2000,
            watch: vec![],
        };
        let mut environment = HashMap::new();
        assert!(crate::shell_env_provider::apply(
            Some(&provider),
            &mut crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            storage.path(),
            &mut environment,
            false
        )
        .is_none());
        let mut config = Config::default();
        config.github.shim = true;
        config.gh_shim.binary_path = Some(binary);
        config.git.co_author = "off".into();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(
            std::env::split_paths(&environment["PATH"]).collect::<Vec<_>>(),
            [
                storage.path().join("shims"),
                tools,
                PathBuf::from("/usr/bin")
            ]
        );
    }

    fn test_thread_file(root: &Path, contents: Option<&[u8]>) {
        let path = root
            .parent()
            .unwrap()
            .join(".cargo")
            .join(ALFONSO_TEST_THREADS_FILE);
        if let Some(contents) = contents {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
    }

    #[test]
    fn worker_thread_budget_skips_absent_invalid_and_oversized_files() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().join("worktree");
        fs::create_dir(&root).unwrap();

        assert_eq!(worker_test_thread_budget(&root), Ok(None));
        let mut environment = HashMap::new();
        inject_worker_test_threads_with(&root, &mut environment, |_| false);
        assert!(environment.is_empty());
        assert!(!WORKER_TEST_THREAD_LOGGED_WORKTREES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .contains(&root));
        for contents in [
            b"\n".as_slice(),
            b"garbage\n",
            b"0\n",
            b"4",
            b"4\r\n",
            b"\xff\n",
        ] {
            test_thread_file(&root, Some(contents));
            assert!(
                matches!(
                    worker_test_thread_budget(&root),
                    Err(WorkerTestThreadBudgetIssue::Invalid(_))
                ),
                "{contents:?}"
            );
            inject_worker_test_threads_with(&root, &mut environment, |_| false);
            assert!(environment.is_empty());
        }
        assert!(WORKER_TEST_THREAD_LOGGED_WORKTREES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .contains(&root));
        let mut extra_logs = 0;
        with_worker_test_thread_log_once(&root, || extra_logs += 1);
        assert_eq!(extra_logs, 0);
        test_thread_file(&root, Some(b"9\n"));
        assert_eq!(worker_test_thread_budget(&root), Ok(Some(9)));
        inject_worker_test_threads_with(&root, &mut environment, |_| false);
        assert_eq!(environment[NEXT_TEST_THREADS_ENV], "9");
        assert_eq!(environment[RUST_TEST_THREADS_ENV], "9");
        test_thread_file(&root, Some(b"256\n"));
        assert_eq!(worker_test_thread_budget(&root), Ok(Some(256)));
        test_thread_file(&root, Some(b"257\n"));
        assert_eq!(
            worker_test_thread_budget(&root),
            Err(WorkerTestThreadBudgetIssue::Oversized("257".into()))
        );
        test_thread_file(&root, Some(b"999999999999999999999999999999999\n"));
        assert!(matches!(
            worker_test_thread_budget(&root),
            Err(WorkerTestThreadBudgetIssue::Oversized(_))
        ));

        let path = root
            .parent()
            .unwrap()
            .join(".cargo")
            .join(ALFONSO_TEST_THREADS_FILE);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            worker_test_thread_budget(&root),
            Err(WorkerTestThreadBudgetIssue::Invalid(_))
        ));
    }

    #[test]
    fn worker_thread_oversized_budget_logs_once_without_injection() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().join("worktree");
        fs::create_dir(&root).unwrap();
        test_thread_file(&root, Some(b"257\n"));
        let mut environment = HashMap::new();
        for _ in 0..2 {
            inject_worker_test_threads_with(&root, &mut environment, |_| false);
            assert!(environment.is_empty());
        }
        let mut extra_logs = 0;
        with_worker_test_thread_log_once(&root, || extra_logs += 1);
        assert_eq!(extra_logs, 0);
        assert!(WORKER_TEST_THREAD_LOGGED_WORKTREES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .contains(&root));
    }

    #[test]
    fn worker_thread_log_once_is_shared_between_issue_kinds() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().join("worktree");
        let mut logs = 0;
        with_worker_test_thread_log_once(&root, || logs += 1);
        with_worker_test_thread_log_once(&root, || logs += 1);
        assert_eq!(logs, 1);
    }

    #[test]
    fn worker_thread_budget_preserves_inherited_and_call_environment_values() {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().join("worktree");
        fs::create_dir(&root).unwrap();
        test_thread_file(&root, Some(b"6\n"));

        let mut environment = HashMap::from([(NEXT_TEST_THREADS_ENV.into(), "13".into())]);
        inject_worker_test_threads_with(&root, &mut environment, |name| {
            name == RUST_TEST_THREADS_ENV
        });
        assert_eq!(environment[NEXT_TEST_THREADS_ENV], "13");
        assert!(!environment.contains_key(RUST_TEST_THREADS_ENV));

        let mut environment = HashMap::from([(RUST_TEST_THREADS_ENV.into(), "17".into())]);
        inject_worker_test_threads_with(&root, &mut environment, |_| false);
        assert_eq!(environment[RUST_TEST_THREADS_ENV], "17");
        assert_eq!(environment[NEXT_TEST_THREADS_ENV], "6");
    }

    #[cfg(unix)]
    const TEST_CO_AUTHOR: &str = "Pair Agent <pair@example.test>";

    #[test]
    fn disabled_features_leave_the_requested_environment_byte_identical() {
        let mut config = Config::default();
        config.github.shim = false;
        config.git = GitConfig::default();
        // At normal priority the environment holds the variable
        // `give_way::CONTROL_ENV`, which AFT removes before the command starts.
        config.bash.priority = crate::config::CommandPriority::Low;
        let before = HashMap::from([
            ("PATH".to_string(), "/one:/two".to_string()),
            ("CUSTOM".to_string(), "value".to_string()),
        ]);
        let mut after = before.clone();
        inject(&config, Path::new("/unused"), &mut after, None).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn privacy_disclaim_control_comes_only_from_config_and_never_reaches_the_child() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut environment =
            HashMap::from([(crate::privacy_spawn::CONTROL_ENV.to_owned(), "1".to_owned())]);
        inject(&config, root.path(), &mut environment, None).unwrap();
        assert!(!environment.contains_key(crate::privacy_spawn::CONTROL_ENV));
        config.bash.disclaim_privacy = true;
        inject(&config, root.path(), &mut environment, None).unwrap();
        assert!(crate::privacy_spawn::requested(&environment));
        let mut command = Command::new("sh");
        apply_to_command(&mut command, &environment);
        assert!(command
            .get_envs()
            .any(|(key, value)| key == crate::privacy_spawn::CONTROL_ENV && value.is_none()));
        let mut pty = portable_pty::CommandBuilder::new("sh");
        pty.env(crate::privacy_spawn::CONTROL_ENV, "1");
        scrub_pty_command(&mut pty, None);
        assert!(pty.get_env(crate::privacy_spawn::CONTROL_ENV).is_none());
    }

    #[test]
    fn give_way_control_comes_only_from_config_and_never_reaches_the_child() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let key = crate::give_way::CONTROL_ENV;
        let mut environment = HashMap::from([(key.to_owned(), "1".to_owned())]);
        config.bash.priority = crate::config::CommandPriority::Low;
        inject(&config, root.path(), &mut environment, None).unwrap();
        assert!(crate::give_way::requested(&environment));
        config.bash.priority = crate::config::CommandPriority::Normal;
        inject(&config, root.path(), &mut environment, None).unwrap();
        assert!(!crate::give_way::requested(&environment));
        let mut command = Command::new("sh");
        apply_to_command(&mut command, &environment);
        assert!(command
            .get_envs()
            .any(|(name, value)| name == key && value.is_none()));
        let mut pty = portable_pty::CommandBuilder::new("sh");
        pty.env(key, "1");
        scrub_pty_command(&mut pty, None);
        assert!(pty.get_env(key).is_none());
        let base = crate::sandbox_spawn::sandboxed_child_environment(&environment, root.path());
        assert!(!base.contains_key(std::ffi::OsStr::new(key)));
    }

    #[test]
    fn gh_shim_ticket_is_set_only_from_the_argument_and_never_inherited() {
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.github.shim = true;
        config.git = GitConfig::default();
        let ticket_key = crate::gh_shim_paths::GH_SHIM_TICKET_ENV;

        // An inherited ticket belongs to some other command and is dropped.
        let mut inherited = HashMap::from([(ticket_key.to_string(), "stale".to_string())]);
        inject(&config, storage.path(), &mut inherited, None).unwrap();
        assert_eq!(inherited.get(ticket_key), None);

        let mut issued = HashMap::from([(ticket_key.to_string(), "stale".to_string())]);
        inject(&config, storage.path(), &mut issued, Some("fresh")).unwrap();
        assert_eq!(issued.get(ticket_key).map(String::as_str), Some("fresh"));
        // Only the ticket crosses into the child; no session id does.
        assert!(issued.keys().all(|key| !key.contains("SESSION")));

        // With the shim off, `gh` never reaches the shim, so no ticket is set.
        config.github.shim = false;
        let mut disabled = HashMap::new();
        inject(&config, storage.path(), &mut disabled, Some("fresh")).unwrap();
        assert_eq!(disabled.get(ticket_key), None);
    }

    #[test]
    fn child_environment_strips_the_complete_subc_credential_family_before_config_gates() {
        let mut config = Config::default();
        config.github.shim = false;
        config.git = GitConfig::default();
        let mut environment = HashMap::from([
            ("SUBC_MODULE_ID".to_string(), "aft".to_string()),
            ("SUBC_LAUNCH_NONCE".to_string(), "nonce".to_string()),
            (
                "SUBC_FUTURE_CREDENTIAL".to_string(),
                "future-secret".to_string(),
            ),
            ("CUSTOM".to_string(), "kept".to_string()),
        ]);

        inject(&config, Path::new("/unused"), &mut environment, None).unwrap();

        assert_eq!(environment.get("CUSTOM").map(String::as_str), Some("kept"));
        assert!(
            environment
                .keys()
                .all(|key| !is_subc_credential_env_key(key)),
            "a subc supervised-spawn credential remained in the child snapshot"
        );
    }

    #[test]
    fn command_adapters_remove_explicit_subc_identity_material() {
        let request_environment = HashMap::from([
            ("SUBC_MODULE_ID".to_string(), "request-aft".to_string()),
            ("CUSTOM".to_string(), "kept".to_string()),
        ]);
        let mut command = Command::new("unused-test-command");
        command
            .env("SUBC_LAUNCH_NONCE", "ambient-nonce")
            .env("SUBC_LAUNCH_NONCE_FD", "3:12345")
            .env("SUBC_FUTURE_CREDENTIAL", "future-secret");
        apply_to_command(&mut command, &request_environment);
        let configured = command
            .get_envs()
            .map(|(key, value)| (key.to_string_lossy().into_owned(), value))
            .collect::<HashMap<_, _>>();
        assert_eq!(
            configured.get("CUSTOM").copied().flatten(),
            Some(std::ffi::OsStr::new("kept"))
        );
        for key in [
            "SUBC_MODULE_ID",
            "SUBC_LAUNCH_NONCE",
            "SUBC_LAUNCH_NONCE_FD",
            "SUBC_FUTURE_CREDENTIAL",
        ] {
            assert_eq!(
                configured.get(key).copied().flatten(),
                None,
                "std::process child retained {key}"
            );
        }

        let mut pty_command = portable_pty::CommandBuilder::new("unused-test-command");
        pty_command.env("SUBC_MODULE_ID", "aft");
        pty_command.env("SUBC_LAUNCH_NONCE", "nonce");
        pty_command.env("SUBC_LAUNCH_NONCE_FD", "3:12345");
        pty_command.env("SUBC_FUTURE_CREDENTIAL", "future-secret");
        pty_command.env("CUSTOM", "kept");
        scrub_pty_command(&mut pty_command, None);
        assert_eq!(
            pty_command.get_env("CUSTOM"),
            Some(std::ffi::OsStr::new("kept"))
        );
        for key in [
            "SUBC_MODULE_ID",
            "SUBC_LAUNCH_NONCE",
            "SUBC_LAUNCH_NONCE_FD",
            "SUBC_FUTURE_CREDENTIAL",
        ] {
            assert_eq!(pty_command.get_env(key), None, "PTY child retained {key}");
        }
    }

    #[test]
    fn source_guard_agent_process_creation_sites_cannot_bypass_the_child_environment_funnel() {
        use std::collections::BTreeSet;
        use std::ffi::OsString;

        macro_rules! registry_sources {
            ($($name:literal),+ $(,)?) => {
                [$(($name, include_str!(concat!("bash_background/registry/", $name)))),+]
            };
        }
        let registry_sources = registry_sources!(
            "agent_output.rs",
            "artifact_access.rs",
            "by_name_guard.rs",
            "cancelled_notices.rs",
            "census.rs",
            "child_exit.rs",
            "compact_tasks.rs",
            "completion.rs",
            "completion_listener.rs",
            "composition.rs",
            "database.rs",
            "display_finish.rs",
            "folder_wait.rs",
            "foreground_wait.rs",
            "garbage_collection.rs",
            "git_blob.rs",
            "journal_tasks.rs",
            "kill.rs",
            "kill_state.rs",
            "launch.rs",
            "launch_reply.rs",
            "legacy_adoption.rs",
            "live_delivery.rs",
            "live_process_count.rs",
            "mod.rs",
            "persisted_exit_recovery.rs",
            "pipe_tail.rs",
            "program_door_wait.rs",
            "program_starts.rs",
            "promotion.rs",
            "pty_capture.rs",
            "recovered_output.rs",
            "recovery.rs",
            "replay_memo.rs",
            "saved_delivery.rs",
            "saved_door_grants.rs",
            "saved_task_file.rs",
            "saved_task_scan.rs",
            "scope_control.rs",
            "session_cleanup.rs",
            "session_stop.rs",
            "status.rs",
            "structured_output.rs",
            "task_index.rs",
            "task_poll.rs",
            "task_records.rs",
            "task_row_mirror.rs",
            "terminal_output.rs",
            "terminal_preview.rs",
            "terminal_reply.rs",
            "terminal_watch_ack.rs",
            "wake_sessions.rs",
            "watch_delivery.rs",
        );
        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory");
        let registry_dir = Path::new(&manifest_dir).join("src/bash_background/registry");
        let on_disk: BTreeSet<_> = fs::read_dir(&registry_dir)
            .unwrap_or_else(|error| {
                panic!(
                    "read registry directory {}: {error}",
                    registry_dir.display()
                )
            })
            .map(|entry| entry.expect("read registry directory entry"))
            .filter(|entry| entry.path().is_file())
            .map(|entry| entry.file_name())
            .filter(|name| {
                let name = name.to_string_lossy();
                name.ends_with(".rs") && !name.ends_with("_tests.rs")
            })
            .collect();
        let included: BTreeSet<_> = registry_sources
            .iter()
            .map(|&(name, _)| OsString::from(name))
            .collect();
        assert_eq!(
            on_disk,
            included,
            "Registry source inventory drifted: add missing files {:?} to the include_str! list; remove stale entries {:?}",
            on_disk.difference(&included).collect::<Vec<_>>(),
            included.difference(&on_disk).collect::<Vec<_>>(),
        );

        let detached: String = registry_sources
            .into_iter()
            // It starts only `pgrep`, with an empty environment, and no shell.
            .filter(|(name, _)| *name != "by_name_guard.rs")
            .map(|(_, source)| source)
            .chain([
                include_str!("bash_background/scope_spawn.rs"),
                include_str!("bash_background/windows_piped_spawn.rs"),
            ])
            .collect();
        let pty_source = include_str!("bash_background/pty_process.rs").replace("\r\n", "\n");
        let pty = pty_source
            .split("// Every test in this module")
            .next()
            .unwrap();
        let sandbox = include_str!("sandbox_spawn.rs");

        // Unix uses the native/fallback adapter; Windows locks shell creation.
        let detached_spawns = detached.matches(".spawn_locked()").count()
            + detached
                .matches("sandbox_spawn::spawn_detached_for_plan(")
                .count();
        assert_eq!(detached_spawns, 2, "agent detached spawn inventory drifted");
        assert_eq!(
            detached
                .matches("agent_child_env::apply_to_command")
                .count(),
            detached_spawns,
            "every detached spawn must apply the scrubbed child environment"
        );

        let pty_spawns = pty.matches("process_spawn::spawn_pty(").count();
        // The macOS opt-in branch has its own privacy-aware fork/exec setup;
        // these inherited alternatives are mutually exclusive cfg paths.
        assert_eq!(pty_spawns, 2, "agent PTY spawn inventory drifted");
        assert_eq!(
            pty.matches("sandbox_spawn::pty_command_for_plan(").count(),
            1,
            "every PTY spawn must use the scrubbed command factory"
        );
        assert!(
            sandbox.contains("agent_child_env::scrub_pty_command(&mut command, Some(env))"),
            "the PTY command factory no longer scrubs child credentials"
        );
    }

    #[cfg(unix)]
    #[test]
    fn configure_maintenance_keeps_the_gh_entry_for_workers_when_main_opts_out() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("aft-first");
        let second = temp.path().join("aft-second");
        write_self_reporting_shim(&first);
        write_self_reporting_shim(&second);
        let mut config = Config::default();
        config.github.shim = true;
        config.gh_shim.binary_path = Some(first);
        maintain(&config, temp.path()).unwrap();
        let entry = temp.path().join("shims/gh");
        assert_eq!(
            fs::read_link(&entry).unwrap(),
            config.gh_shim.binary_path.as_deref().unwrap()
        );

        config.gh_shim.binary_path = Some(second);
        maintain(&config, temp.path()).unwrap();
        assert_eq!(
            fs::read_link(&entry).unwrap(),
            config.gh_shim.binary_path.as_deref().unwrap()
        );

        config.github.shim = false;
        maintain(&config, temp.path()).unwrap();
        assert_eq!(
            fs::read_link(&entry).unwrap(),
            *config.gh_shim.binary_path.as_ref().unwrap()
        );

        let mut worker = HashMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        let mut main = worker.clone();
        crate::sandbox_spawn::with_worker_jail(true, || {
            inject(&config, temp.path(), &mut worker, Some("main-only-ticket"))
        })
        .unwrap();
        let output = Command::new("/bin/sh")
            .args(["-c", "command -v gh"])
            .env("PATH", &worker["PATH"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            entry.to_str().unwrap()
        );
        assert!(!worker.contains_key(crate::gh_shim_paths::GH_SHIM_TICKET_ENV));

        inject(&config, temp.path(), &mut main, None).unwrap();
        assert_eq!(main["PATH"], "/usr/bin:/bin");
        assert!(!main.contains_key(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV));
    }

    #[cfg(unix)]
    #[test]
    fn configure_maintenance_refuses_harnesses_and_preserves_verified_shims() {
        let temp = tempfile::tempdir().unwrap();
        let verified = temp.path().join("aft-verified");
        let harness = temp.path().join("aft-test-harness");
        write_self_reporting_shim(&verified);
        write_executable(
            &harness,
            "#!/bin/sh\nif [ \"${2:-}\" = \"--shim-version\" ]; then exit 2; fi\nexit 0\n",
        );

        let mut config = Config::default();
        config.github.shim = true;
        config.gh_shim.binary_path = Some(verified.clone());
        maintain(&config, temp.path()).unwrap();
        let entry = temp.path().join("shims/gh");
        assert_eq!(fs::read_link(&entry).unwrap(), verified);

        config.gh_shim.binary_path = Some(harness);
        maintain(&config, temp.path()).unwrap();
        assert_eq!(
            fs::read_link(&entry).unwrap(),
            verified,
            "a rejected candidate must not replace a verified shim"
        );

        fs::remove_file(&entry).unwrap();
        maintain(&config, temp.path()).unwrap();
        assert_eq!(fs::read(&entry).unwrap(), refusing_gh_script());

        config.gh_shim.binary_path = Some(verified.clone());
        maintain(&config, temp.path()).unwrap();
        assert_eq!(fs::read_link(&entry).unwrap(), verified);
    }

    #[cfg(unix)]
    #[test]
    fn unverified_shim_refuses_child_without_falling_through_path() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let candidate = temp.path().join("broken-aft");
        write_executable(&candidate, "#!/bin/sh\nexit 2\n");
        let real_dir = temp.path().join("real-bin");
        fs::create_dir(&real_dir).unwrap();
        let marker = temp.path().join("real-gh-ran");
        write_executable(
            &real_dir.join("gh"),
            &format!("#!/bin/sh\n: > '{}'\n", marker.display()),
        );
        let mut config = Config::default();
        config.github.shim = true;
        config.git.co_author = "off".to_string();
        config.gh_shim.binary_path = Some(candidate);
        let mut environment =
            HashMap::from([("PATH".to_string(), real_dir.to_string_lossy().into_owned())]);
        inject(&config, temp.path(), &mut environment, None).unwrap();
        let shims = temp.path().join("shims");
        assert_eq!(environment[GH_SHIMS_DIR_ENV], shims.to_string_lossy());
        assert_eq!(
            fs::metadata(shims.join("gh")).unwrap().permissions().mode() & 0o777,
            crate::private_storage::DIR_MODE
        );
        let output = Command::new("/bin/sh")
            .args(["-c", "gh --status"])
            .env_clear()
            .envs(&environment)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(86));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "gh: AFT could not verify its GitHub shim for this shell, so this command was not run. Run it again; if it keeps failing, AFT's log names the reason.\n"
        );
        assert!(!marker.exists(), "the operator's gh must never be reached");
    }

    #[test]
    fn generated_hook_stays_posix_and_documents_joint_agent_attribution() {
        let hook = managed_git_hook_contents(PREPARE_COMMIT_MSG);
        assert!(hook.starts_with("#!/bin/sh\n"));
        assert!(!hook.contains("[["));
        assert!(!hook.contains("function "));
        assert!(!hook.contains("mason:*)"));
        assert!(hook.contains("do not\n# receive an attribution exemption"));
        assert!(hook.contains("git interpret-trailers --in-place --if-exists doNothing"));
        assert!(hook.contains("--trailer \"Co-authored-by=$identity\" \"$msg_file\""));
        assert!(!hook.contains(">> \"$msg_file\""));
    }

    #[cfg(unix)]
    fn run_git(repo: &Path, args: &[&str], environment: &HashMap<String, String>) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .envs(environment)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed: {status}");
    }

    // The timeout turns a dispatcher that re-enters itself (an infinite hook
    // loop) into a failure; it is not a bound on commit latency. A hook-chained
    // commit spawns several git and shell processes, which under a parallel test
    // gate on macOS can take multiple seconds each, so keep it far above that.
    #[cfg(unix)]
    const HOOK_REENTRY_GUARD: Duration = Duration::from_secs(60);

    #[cfg(unix)]
    fn run_git_with_timeout(
        repo: &Path,
        args: &[&str],
        environment: &HashMap<String, String>,
        timeout: Duration,
    ) -> std::process::Output {
        use std::process::Stdio;

        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(repo)
            .envs(environment)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::bash_background::process::start_new_session(&mut command);
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if Instant::now() >= deadline {
                crate::bash_background::process::terminate_process(&mut child);
                let output = child.wait_with_output().unwrap();
                panic!(
                    "git {args:?} exceeded {timeout:?}; stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn initialize_repo(repo: &Path) {
        fs::create_dir_all(repo).unwrap();
        let environment = HashMap::new();
        run_git(repo, &["init", "--quiet"], &environment);
        run_git(repo, &["config", "user.name", "AFT Test"], &environment);
        run_git(
            repo,
            &["config", "user.email", "aft-test@example.test"],
            &environment,
        );
        fs::write(repo.join("tracked.txt"), "one\n").unwrap();
        run_git(repo, &["add", "tracked.txt"], &environment);
    }

    #[cfg(unix)]
    fn prepare_merge_fixture(repo: &Path) {
        let environment = HashMap::new();
        initialize_repo(repo);
        run_git(repo, &["commit", "--quiet", "-m", "initial"], &environment);
        run_git(repo, &["checkout", "--quiet", "-b", "topic"], &environment);
        fs::write(repo.join("topic.txt"), "topic\n").unwrap();
        run_git(repo, &["add", "topic.txt"], &environment);
        run_git(repo, &["commit", "--quiet", "-m", "topic"], &environment);
        run_git(repo, &["checkout", "--quiet", "-"], &environment);
    }

    #[cfg(unix)]
    fn commit_message(repo: &Path) -> String {
        let output = std::process::Command::new("git")
            .args(["cat-file", "commit", "HEAD"])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .split_once("\n\n")
            .unwrap()
            .1
            .to_string()
    }

    #[cfg(unix)]
    fn co_author_environment(storage: &Path) -> HashMap<String, String> {
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = TEST_CO_AUTHOR.to_string();
        let mut environment = HashMap::new();
        git_hook_version::with_answer(false, || inject(&config, storage, &mut environment, None))
            .unwrap();
        environment
    }

    #[cfg(unix)]
    fn expected_co_author_message(subject: &str) -> String {
        format!("{subject}\n\nCo-authored-by: {TEST_CO_AUTHOR}\n")
    }

    #[cfg(unix)]
    fn assert_single_co_author_message(message: &str, subject: &str) {
        assert_eq!(message, expected_co_author_message(subject));
        assert_eq!(message.matches("Co-authored-by:").count(), 1);
    }

    #[cfg(unix)]
    fn run_generated_hook(
        repo: &Path,
        hook: &Path,
        message_file: &Path,
        environment: &HashMap<String, String>,
    ) {
        let status = std::process::Command::new(hook)
            .arg(message_file)
            .current_dir(repo)
            .envs(environment)
            .status()
            .unwrap();
        assert!(status.success(), "generated hook failed: {status}");
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        crate::executable_cache::write_executable(path, body.as_bytes()).unwrap();
    }

    #[cfg(unix)]
    fn write_self_reporting_shim(path: &Path) {
        write_executable(
            path,
            "#!/bin/sh\nif [ \"${1:-}\" = \"gh-shim\" ] && [ \"${2:-}\" = \"--shim-version\" ]; then\n  printf '%s\\n' '{\"shim_version\":\"test\",\"gh_routing_schema_floor\":1}'\n  exit 0\nfi\nexit 1\n",
        );
    }

    #[test]
    fn child_environment_propagates_explicit_storage_override_but_never_originates_one() {
        let _guard = crate::test_env::process_env_lock();
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.git.co_author = "Pair Agent <pair@example.test>".to_string();

        // No explicit override in the parent: the child gets NONE. Injecting the
        // default-resolved root as an explicit env var would outrank XDG-based
        // isolation in nested processes (the 41-fixture field incident).
        let previous = std::env::var_os(STORAGE_DIR_ENV);
        std::env::remove_var(STORAGE_DIR_ENV);
        let mut environment = HashMap::new();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment.get(STORAGE_DIR_ENV), None);

        // Explicit override present: propagated verbatim so spawned children
        // stay in the same storage universe (the original leak-class fix).
        let explicit = tempfile::tempdir().unwrap();
        std::env::set_var(STORAGE_DIR_ENV, explicit.path());
        let mut environment = HashMap::new();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(
            environment.get(STORAGE_DIR_ENV),
            Some(&explicit.path().to_string_lossy().into_owned())
        );
        match previous {
            Some(value) => std::env::set_var(STORAGE_DIR_ENV, value),
            None => std::env::remove_var(STORAGE_DIR_ENV),
        }
    }

    #[cfg(unix)]
    #[test]
    fn generated_hook_separates_a_merge_subject_without_a_final_newline() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        prepare_merge_fixture(&repo);

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &[
                "merge",
                "--no-ff",
                "--quiet",
                "-m",
                "merge subject",
                "topic",
            ],
            &environment,
        );

        assert_single_co_author_message(&commit_message(&repo), "merge subject");
    }

    #[cfg(unix)]
    #[test]
    fn generated_hook_keeps_plain_commit_m_messages_in_trailer_form() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "plain subject"],
            &environment,
        );

        assert_single_co_author_message(&commit_message(&repo), "plain subject");
    }

    #[cfg(unix)]
    #[test]
    fn generated_hook_does_not_duplicate_a_trailer_when_rerun() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        let environment = co_author_environment(&storage);
        let hook = managed_git_hooks_dir(&storage).join(PREPARE_COMMIT_MSG);
        let message_file = repo.join("message");
        fs::write(&message_file, "rerun subject").unwrap();

        run_generated_hook(&repo, &hook, &message_file, &environment);
        run_generated_hook(&repo, &hook, &message_file, &environment);

        assert_single_co_author_message(
            &fs::read_to_string(message_file).unwrap(),
            "rerun subject",
        );
    }

    #[cfg(unix)]
    #[test]
    fn generated_hook_does_nothing_when_another_co_author_exists() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        let environment = co_author_environment(&storage);
        let hook = managed_git_hooks_dir(&storage).join(PREPARE_COMMIT_MSG);
        let message_file = repo.join("message");
        let original = "existing subject\n\nCo-authored-by: Other Agent <other@example.test>\n";
        fs::write(&message_file, original).unwrap();

        run_generated_hook(&repo, &hook, &message_file, &environment);

        assert_eq!(fs::read_to_string(message_file).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn generated_hook_and_chained_sibling_add_only_one_matching_trailer() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        prepare_merge_fixture(&repo);
        let local_hook = repo.join(".git/hooks/prepare-commit-msg");
        write_executable(
            &local_hook,
            "#!/bin/sh\nprintf '%s\\n' invoked > sibling-hook-ran\ngit interpret-trailers --in-place --if-exists doNothing --trailer \"Co-authored-by=Pair Agent <pair@example.test>\" \"$1\"\n",
        );

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &[
                "merge",
                "--no-ff",
                "--quiet",
                "-m",
                "chained merge subject",
                "topic",
            ],
            &environment,
        );

        assert_eq!(
            fs::read_to_string(repo.join("sibling-hook-ran")).unwrap(),
            "invoked\n"
        );
        assert_single_co_author_message(&commit_message(&repo), "chained merge subject");
    }

    /// Every storage root (every test, every project) must share one hook set.
    /// macOS scans each newly created executable on its first run, so a fresh
    /// copy per storage root costs a security scan per hook per root.
    #[cfg(unix)]
    #[test]
    fn separate_storage_roots_share_one_hook_set_without_rewriting_it() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let first_storage = temp.path().join("first-storage");
        let second_storage = temp.path().join("second-storage");
        let first = co_author_environment(&first_storage);
        let first_dir = PathBuf::from(first.get("GIT_CONFIG_VALUE_0").unwrap());
        let snapshot = |dir: &Path| {
            // A quarantine directory is AFT's own and may persist in the shared
            // set from an earlier repair; only the hook files matter here.
            let mut entries = fs::read_dir(dir)
                .unwrap()
                .filter(|entry| {
                    entry.as_ref().unwrap().file_name() != GIT_HOOKS_QUARANTINE_DIR_NAME
                })
                .map(|entry| {
                    let entry = entry.unwrap();
                    let metadata = fs::symlink_metadata(entry.path()).unwrap();
                    (
                        entry.file_name(),
                        metadata.ino(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                    )
                })
                .collect::<Vec<_>>();
            entries.sort();
            entries
        };
        let before = snapshot(&first_dir);

        let second = co_author_environment(&second_storage);
        let second_dir = PathBuf::from(second.get("GIT_CONFIG_VALUE_0").unwrap());

        assert_eq!(
            second_dir, first_dir,
            "two storage roots selected different hook directories"
        );
        assert!(
            !first_dir.starts_with(&first_storage) && !second_dir.starts_with(&second_storage),
            "the shared hook set must live outside every storage root: {}",
            first_dir.display()
        );
        assert_eq!(before.len(), MANAGED_GIT_HOOK_NAMES.len());
        assert_eq!(
            snapshot(&second_dir),
            before,
            "the second install created, replaced, or touched a hook file"
        );
    }

    #[test]
    fn hook_set_root_follows_the_aft_cache_root_and_ignores_relative_values() {
        let storage = Path::new("/storage");
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        let root = |pairs, windows| managed_git_hooks_root_from(lookup(pairs), windows, storage);

        #[cfg(unix)]
        {
            assert_eq!(
                root(
                    &[("AFT_CACHE_DIR", "/explicit"), ("HOME", "/home/u")],
                    false
                ),
                Path::new("/explicit/git-hooks")
            );
            assert_eq!(
                root(&[("XDG_CACHE_HOME", "/xdg"), ("HOME", "/home/u")], false),
                Path::new("/xdg/aft/git-hooks")
            );
            assert_eq!(
                root(
                    &[("XDG_CACHE_HOME", "relative"), ("HOME", "/home/u")],
                    false
                ),
                Path::new("/home/u/.cache/aft/git-hooks")
            );
        }
        assert_eq!(root(&[], false), Path::new("/storage/git-hooks"));
        #[cfg(windows)]
        {
            assert_eq!(
                root(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")], true),
                Path::new(r"C:\Users\u\AppData\Local\aft\git-hooks")
            );
            assert_eq!(
                root(&[("USERPROFILE", r"C:\Users\u")], true),
                Path::new(r"C:\Users\u\AppData\Local\aft\git-hooks")
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn managed_file_destination_exists_until_publication() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("managed.cmd");
        fs::write(&path, b"old bytes").unwrap();
        install_managed_file_before_publish(&path, b"new bytes", false, || {
            assert_eq!(fs::read(&path).unwrap(), b"old bytes");
        })
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new bytes");
    }

    #[test]
    fn hook_maintenance_holds_a_cross_process_lock() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        const HOLDER_ENV: &str = "AFT_TEST_HOOK_MAINTENANCE_HOLDER";
        const WAITING: &str = "HOOK_MAINTENANCE_WAITING";
        const ACQUIRED: &str = "HOOK_MAINTENANCE_ACQUIRED";
        const RELEASED: &str = "HOOK_MAINTENANCE_RELEASED";

        if let Some(hooks) = std::env::var_os(HOLDER_ENV) {
            println!("{WAITING}");
            std::io::stdout().flush().unwrap();
            let guard = lock_hook_maintenance(&PathBuf::from(hooks)).unwrap();
            println!("{ACQUIRED}");
            std::io::stdout().flush().unwrap();
            let mut release = String::new();
            std::io::stdin().lock().read_line(&mut release).unwrap();
            assert_eq!(release.trim_end(), "release");
            drop(guard);
            println!("{RELEASED}");
            std::io::stdout().flush().unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let hooks = temp
            .path()
            .join("git-hooks")
            .join(&managed_git_hook_set().key);
        let guard = lock_hook_maintenance(&hooks).unwrap();
        let other = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(hooks.parent().unwrap().join(".maintenance.lock"))
            .unwrap();
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("agent_child_env::tests::hook_maintenance_holds_a_cross_process_lock")
            .arg("--nocapture")
            .env(HOLDER_ENV, &hooks)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Lines arrive on a reader thread so each handshake step can carry a
        // deadline: a holder that never acquires (or a parent that never
        // releases) fails the test with the missing signal instead of hanging.
        let holder_stdout = BufReader::new(holder.stdout.take().unwrap());
        let mut holder_stdin = holder.stdin.take().unwrap();
        let (lines_tx, lines_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in holder_stdout.lines().map_while(Result::ok) {
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut wait_for_signal = |expected: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                match lines_rx.recv_timeout(remaining) {
                    Ok(line) if line.trim_end() == expected => break,
                    Ok(_) => continue,
                    Err(error) => {
                        let _ = holder.kill();
                        let _ = holder.wait();
                        panic!("lock holder did not signal {expected} within 30 s ({error})");
                    }
                }
            }
        };
        let try_is_blocked = |file: &fs::File| {
            let result = file.try_lock();
            let blocked = matches!(&result, Err(std::fs::TryLockError::WouldBlock));
            if result.is_ok() {
                file.unlock().unwrap();
            }
            blocked
        };
        wait_for_signal(WAITING);
        let blocked_while_guard_held = try_is_blocked(&other);
        drop(guard);
        wait_for_signal(ACQUIRED);
        let blocked_while_child_holds = try_is_blocked(&other);
        writeln!(holder_stdin, "release").unwrap();
        wait_for_signal(RELEASED);
        drop(wait_for_signal);
        assert!(holder.wait().unwrap().success());
        assert!(blocked_while_guard_held);
        assert!(blocked_while_child_holds);
        other.try_lock().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn probe_deadline_and_minimal_environment() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        write_executable(&binary, "#!/bin/sh\nexec /bin/sleep 60\n");
        let error = probe_gh_shim_binary_with_budget(&binary, Duration::ZERO).unwrap_err();
        assert!(matches!(error, ShimProbeFailure::TimedOut), "{error}");
        write_executable(&binary, "#!/bin/sh\n[ -z \"${HOME:-}\" ] || exit 1\nprintf '%s' '{\"shim_version\":\"test\",\"gh_routing_schema_floor\":1}'\n");
        probe_gh_shim_binary_uncached(&binary).unwrap();
    }

    /// The identity report is a small JSON object. A candidate that prints
    /// more than the report budget (64 KiB) is rejected without loading its
    /// output, even when the output is a valid report padded with whitespace.
    #[cfg(unix)]
    #[test]
    fn probe_rejects_an_oversized_identity_report() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        write_executable(
            &binary,
            &format!(
                "#!/bin/sh\nprintf '%s' '{{\"shim_version\":\"test\",\"gh_routing_schema_floor\":1}}'\nhead -c {} /dev/zero | tr '\\0' ' '\n",
                64 * 1024 + 1
            ),
        );
        let error = probe_gh_shim_binary_with_budget(&binary, Duration::from_secs(60)).unwrap_err();
        assert!(
            matches!(&error, ShimProbeFailure::Rejected(reason) if reason.contains("exceeds")),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_failure_can_be_retried_without_changing_binary() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        let marker = temp.path().join("first-call");
        write_executable(&binary, &format!("#!/bin/sh\nif [ ! -f '{}' ]; then : > '{}'; exit 1; fi\nprintf '%s' '{{\"shim_version\":\"test\",\"gh_routing_schema_floor\":1}}'\n", marker.display(), marker.display()));
        assert!(probe_gh_shim_binary(&binary).is_err());
        probe_gh_shim_binary(&binary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_probe_warms_once_then_installs_verified_shim() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        write_self_reporting_shim(&binary);
        let slow = temp.path().join("slow-probe");
        write_executable(&slow, "#!/bin/sh\nexec /bin/sleep 60\n");
        let mut config = Config::default();
        config.github.shim = true;
        config.git.co_author = "off".to_string();
        config.gh_shim.binary_path = Some(binary.clone());
        let mut budgets = Vec::new();
        maintain_with_probe(&config, temp.path(), |candidate| {
            probe_gh_shim_binary_with_recovery(candidate, |path, budget| {
                assert_eq!(path, binary);
                budgets.push(budget);
                if budgets.len() == 1 {
                    probe_gh_shim_binary_with_budget(&slow, Duration::ZERO)
                } else {
                    probe_gh_shim_binary_with_budget(path, budget)
                }
            })
        })
        .unwrap();
        assert_eq!(
            budgets,
            [
                Duration::from_secs(2),
                Duration::from_secs(30),
                Duration::from_secs(2)
            ]
        );
        assert_eq!(fs::read_link(temp.path().join("shims/gh")).unwrap(), binary);
    }

    #[cfg(unix)]
    #[test]
    fn repeated_probe_timeout_installs_refusal_and_later_validation_repairs_it() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        write_self_reporting_shim(&binary);
        let mut config = Config::default();
        config.github.shim = true;
        config.git.co_author = "off".to_string();
        config.gh_shim.binary_path = Some(binary.clone());
        let mut calls = 0;
        maintain_with_probe(&config, temp.path(), |candidate| {
            probe_gh_shim_binary_with_recovery(candidate, |_, budget| {
                calls += 1;
                if budget == SHIM_WARMUP_BUDGET {
                    Ok(())
                } else {
                    Err(ShimProbeFailure::TimedOut)
                }
            })
        })
        .unwrap();
        assert_eq!(calls, 3, "only one warm-up and one retry are allowed");
        let entry = temp.path().join("shims/gh");
        assert_eq!(fs::read(&entry).unwrap(), refusing_gh_script());
        maintain(&config, temp.path()).unwrap();
        assert_eq!(fs::read_link(entry).unwrap(), binary);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_shim_identity_does_not_warm_or_retry() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("aft-probe");
        for answer in [
            "printf '%s' '{\"shim_version\":\"\",\"gh_routing_schema_floor\":1}'",
            "printf '%s' '{\"shim_version\":\"test\",\"gh_routing_schema_floor\":0}'",
            "printf '%s' 'not JSON'",
            "exit 2",
        ] {
            write_executable(&binary, &format!("#!/bin/sh\n{answer}\n"));
            let mut calls = 0;
            let error = probe_gh_shim_binary_with_recovery(&binary, |path, budget| {
                calls += 1;
                probe_gh_shim_binary_with_budget(path, budget)
            })
            .unwrap_err();
            assert_eq!(calls, 1, "a bad answer must fail immediately: {error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn gh_staging_names_are_unique_per_call() {
        let temp = tempfile::tempdir().unwrap();
        assert_ne!(
            gh_entry_staging_path(temp.path()),
            gh_entry_staging_path(temp.path())
        );
    }

    #[test]
    fn git_config_injection_preserves_user_entries() {
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "Agent <agent@example.com>".to_string();
        let mut environment = HashMap::from([
            ("GIT_CONFIG_COUNT".into(), "2".into()),
            ("GIT_CONFIG_KEY_0".into(), "user.name".into()),
            ("GIT_CONFIG_VALUE_0".into(), "Original".into()),
            ("GIT_CONFIG_KEY_1".into(), "core.hooksPath".into()),
            ("GIT_CONFIG_VALUE_1".into(), "/user/hooks".into()),
        ]);
        git_hook_version::with_answer(false, || {
            inject(&config, storage.path(), &mut environment, None)
        })
        .unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "3");
        assert_eq!(environment["GIT_CONFIG_VALUE_0"], "Original");
        assert_eq!(environment["GIT_CONFIG_VALUE_1"], "/user/hooks");
        assert_eq!(environment["GIT_CONFIG_KEY_2"], "core.hooksPath");
        git_hook_version::with_answer(false, || {
            inject(&config, storage.path(), &mut environment, None)
        })
        .unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "3", "re-injection stacked");
        config.git.co_author = "off".into();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "2");
        assert_eq!(environment["GIT_CONFIG_VALUE_0"], "Original");
        assert_eq!(environment["GIT_CONFIG_VALUE_1"], "/user/hooks");
        assert!(!environment.contains_key("GIT_CONFIG_KEY_2"));
    }

    #[test]
    fn git_hooks_replace_inherited_forms_and_keep_user_numbered_config() {
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "Agent <agent@example.com>".into();
        let mut environment = HashMap::from([
            ("GIT_CONFIG_COUNT".into(), "4".into()),
            ("GIT_CONFIG_KEY_0".into(), "hook.user-hook.event".into()),
            ("GIT_CONFIG_VALUE_0".into(), PREPARE_COMMIT_MSG.into()),
            ("GIT_CONFIG_KEY_1".into(), "hook.user-hook.command".into()),
            ("GIT_CONFIG_VALUE_1".into(), "./user-hook".into()),
            ("GIT_CONFIG_KEY_2".into(), HOOKS_PATH_KEY.into()),
            ("GIT_CONFIG_VALUE_2".into(), "my hooks".into()),
            ("GIT_CONFIG_KEY_3".into(), HOOKS_PATH_KEY.into()),
            (
                "GIT_CONFIG_VALUE_3".into(),
                storage
                    .path()
                    .join(GIT_HOOKS_DIR_NAME)
                    .display()
                    .to_string(),
            ),
        ]);
        git_hook_version::with_answer(true, || {
            inject(&config, storage.path(), &mut environment, None)
        })
        .unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "5");
        assert_eq!(environment["GIT_CONFIG_KEY_3"], CONFIGURED_HOOK_EVENT);
        assert_eq!(environment["GIT_CONFIG_KEY_4"], CONFIGURED_HOOK_COMMAND);

        let mut remote = environment
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect();
        remove_local_git_settings(&mut remote, storage.path());
        assert_eq!(remote[std::ffi::OsStr::new("GIT_CONFIG_COUNT")], "3");
        assert!(!remote.contains_key(std::ffi::OsStr::new("GIT_CONFIG_VALUE_4")));

        git_hook_version::with_answer(false, || {
            inject(&config, storage.path(), &mut environment, None)
        })
        .unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "4");
        assert_eq!(environment["GIT_CONFIG_KEY_3"], HOOKS_PATH_KEY);
        config.git.co_author = "off".into();
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert_eq!(environment["GIT_CONFIG_COUNT"], "3");
        assert_eq!(environment["GIT_CONFIG_KEY_0"], "hook.user-hook.event");
        assert_eq!(environment["GIT_CONFIG_KEY_1"], "hook.user-hook.command");
        assert_eq!(environment["GIT_CONFIG_VALUE_1"], "./user-hook");
        assert_eq!(environment["GIT_CONFIG_VALUE_2"], "my hooks");
        assert!(!environment.contains_key(CONFIGURED_HOOK_ENV));
    }

    #[test]
    fn local_proxy_git_config_appends_with_or_without_co_author() {
        for (co_author, schannel) in [(false, false), (true, false), (false, true), (true, true)] {
            let storage = tempfile::tempdir().unwrap();
            let mut environment = HashMap::from([
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "user.name".into()),
                ("GIT_CONFIG_VALUE_0".into(), "Original".into()),
            ]);
            if co_author {
                append_managed_git_config(&mut environment, storage.path());
            }
            let offset = if co_author { 2 } else { 1 };
            environment.insert("GIT_ASKPASS".into(), "must-not-run".into());
            environment.insert("SSH_ASKPASS".into(), "must-not-run".into());
            environment.insert("GIT_TERMINAL_PROMPT".into(), "1".into());
            append_secret_proxy_git_config(
                &mut environment,
                "http://per-call-proxy",
                Path::new("/public/ca.pem"),
                schannel,
            );
            let mut expected = vec![
                ("http.proxy", "http://per-call-proxy"),
                ("http.sslCAInfo", "/public/ca.pem"),
                ("credential.helper", ""),
                ("core.askPass", ""),
                ("http.proxyAuthMethod", "basic"),
            ];
            if schannel {
                expected.push(("http.sslBackend", "schannel"));
                expected.push(("http.schannelUseSSLCAInfo", "true"));
                expected.push(("http.schannelCheckRevoke", "best-effort"));
            }
            assert_eq!(
                environment["GIT_CONFIG_COUNT"],
                (offset + expected.len()).to_string()
            );
            assert_eq!(environment["GIT_CONFIG_VALUE_0"], "Original");
            for (index, &(key, value)) in expected.iter().enumerate() {
                assert_eq!(
                    environment[&format!("GIT_CONFIG_KEY_{}", offset + index)],
                    key
                );
                assert_eq!(
                    environment[&format!("GIT_CONFIG_VALUE_{}", offset + index)],
                    value
                );
            }
            assert!(!environment.contains_key("GIT_ASKPASS"));
            assert!(!environment.contains_key("SSH_ASKPASS"));
            assert_eq!(environment["GIT_TERMINAL_PROMPT"], "0");
            assert_eq!(
                environment
                    .keys()
                    .filter(|key| key.starts_with("GIT_CONFIG_KEY_"))
                    .count(),
                offset + expected.len()
            );
        }
    }

    #[test]
    fn nested_feature_off_drops_only_managed_proxy_git_entries() {
        let storage = tempfile::tempdir().unwrap();
        let original = HashMap::from([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "http.proxy".into()),
            ("GIT_CONFIG_VALUE_0".into(), "user-proxy".into()),
        ]);
        for schannel in [false, true] {
            let mut inherited = original.clone();
            append_secret_proxy_git_config(
                &mut inherited,
                "http://per-call-token@127.0.0.1:1",
                Path::new("/call/git-trust.pem"),
                schannel,
            );
            remove_managed_git_config(&mut inherited, storage.path());
            assert_eq!(inherited, original);
        }
    }

    #[test]
    fn unrelated_git_hooks_suffix_survives_cleanup() {
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "off".into();
        // At normal priority the environment holds the variable
        // `give_way::CONTROL_ENV`, which AFT removes before the command starts.
        config.bash.priority = crate::config::CommandPriority::Low;
        for path in [
            storage.path().join("user/git-hooks"),
            storage
                .path()
                .join("user/git-hooks")
                .join(&managed_git_hook_set().key),
        ] {
            let mut environment = HashMap::from([
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "core.hooksPath".into()),
                (
                    "GIT_CONFIG_VALUE_0".into(),
                    path.to_string_lossy().into_owned(),
                ),
            ]);
            let original = environment.clone();
            inject(&config, storage.path(), &mut environment, None).unwrap();
            assert_eq!(environment, original);
        }
    }

    #[test]
    fn managed_hooks_path_recognition_covers_keyed_and_legacy_directories() {
        let storage = tempfile::tempdir().unwrap();
        let key = &managed_git_hook_set().key;
        assert_eq!(key.len(), GIT_HOOK_SET_KEY_LEN);
        assert!(is_managed_git_hooks_path(
            &managed_git_hooks_dir(storage.path()),
            storage.path()
        ));
        assert!(is_managed_git_hooks_path(
            &storage.path().join(GIT_HOOKS_DIR_NAME),
            storage.path()
        ));
        assert!(!is_managed_git_hooks_path(
            &Path::new("/repo").join(GIT_HOOKS_DIR_NAME).join("custom"),
            storage.path()
        ));
        assert!(!is_managed_git_hooks_path(
            &Path::new("/repo/.githooks").join(key),
            storage.path()
        ));
    }

    #[test]
    fn disabled_attribution_strips_an_inherited_keyed_hooks_path() {
        let mut config = Config::default();
        config.github.shim = false;
        config.git = GitConfig::default();
        let storage = tempfile::tempdir().unwrap();
        let keyed = managed_git_hooks_dir(storage.path());
        let mut environment = HashMap::from([
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            ("GIT_CONFIG_KEY_0".to_string(), "core.hooksPath".to_string()),
            (
                "GIT_CONFIG_VALUE_0".to_string(),
                keyed.to_string_lossy().into_owned(),
            ),
        ]);
        // At normal priority the environment holds the variable
        // `give_way::CONTROL_ENV`, which AFT removes before the command starts.
        config.bash.priority = crate::config::CommandPriority::Low;
        inject(&config, storage.path(), &mut environment, None).unwrap();
        assert!(environment.is_empty(), "{environment:?}");
    }

    /// Many processes and tests install the same shared set at once; each must
    /// succeed and the result must be one complete, executable set with no
    /// staging leftovers.
    #[test]
    fn concurrent_installers_produce_one_complete_hook_set() {
        let temp = tempfile::tempdir().unwrap();
        let hooks_dir = temp
            .path()
            .join(GIT_HOOKS_DIR_NAME)
            .join(&managed_git_hook_set().key);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let workers = (0..4)
            .map(|_| {
                let hooks_dir = hooks_dir.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    ensure_managed_git_hooks(&hooks_dir)
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }

        for (name, contents) in &managed_git_hook_set().hooks {
            assert_eq!(fs::read_to_string(hooks_dir.join(name)).unwrap(), *contents);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(hooks_dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o700, "{name} is not owner-only executable");
            }
        }
        assert_eq!(
            fs::read_dir(&hooks_dir).unwrap().count(),
            MANAGED_GIT_HOOK_NAMES.len()
        );
        let mut siblings = fs::read_dir(hooks_dir.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        siblings.sort();
        let mut expected = vec![
            OsString::from(".maintenance.lock"),
            OsString::from(LEGACY_HOOK_STATE_FILE),
            OsString::from(&managed_git_hook_set().key),
        ];
        expected.sort();
        assert_eq!(
            siblings, expected,
            "staging directories were left behind: {siblings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_generates_the_complete_posix_dispatcher_set() {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path().join("storage");
        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = TEST_CO_AUTHOR.to_string();

        maintain(&config, &storage).unwrap();

        let hooks_dir = managed_git_hooks_dir(&storage);
        // The set is shared per user, so an earlier repair may have left AFT's
        // own quarantine directory beside the dispatchers.
        let mut generated = fs::read_dir(&hooks_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != GIT_HOOKS_QUARANTINE_DIR_NAME)
            .collect::<Vec<_>>();
        generated.sort();
        let mut expected = MANAGED_GIT_HOOK_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(generated, expected);
        for name in MANAGED_GIT_HOOK_NAMES {
            let body = fs::read_to_string(hooks_dir.join(name)).unwrap();
            assert!(
                body.starts_with("#!/bin/sh\n"),
                "{name} is not a POSIX hook"
            );
            assert!(body.contains(&format!("hook_name={name}\n")));
            assert!(!body.lines().any(|line| {
                !line.trim_start().starts_with('#') && line.contains("rev-parse --git-path")
            }));
            assert!(body.contains("rev-parse --git-dir"));
            assert!(body.contains("-ef \"$0\""));
            let status = Command::new("/bin/sh")
                .arg("-n")
                .arg(hooks_dir.join(name))
                .status()
                .unwrap();
            assert!(status.success(), "{name} is not valid POSIX shell syntax");
        }
    }

    #[cfg(unix)]
    #[test]
    fn maintenance_quarantines_contamination_logs_and_regenerates() {
        let temp = tempfile::tempdir().unwrap();
        // Contaminating the shared per-user set would disturb concurrently
        // running tests, so this exercises a private copy of the same layout.
        let hooks_dir = temp
            .path()
            .join(GIT_HOOKS_DIR_NAME)
            .join(&managed_git_hook_set().key);
        ensure_managed_git_hooks(&hooks_dir).unwrap();
        fs::write(
            hooks_dir.join("pre-commit"),
            "#!/bin/sh\necho foreign lefthook fallback\n",
        )
        .unwrap();
        fs::write(hooks_dir.join("unknown-manager-hook"), "foreign\n").unwrap();

        ensure_managed_git_hooks(&hooks_dir).unwrap();

        assert_eq!(
            fs::read_to_string(hooks_dir.join("pre-commit")).unwrap(),
            managed_git_hook_contents("pre-commit")
        );
        let quarantined = fs::read_dir(hooks_dir.join(GIT_HOOKS_QUARANTINE_DIR_NAME))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(quarantined.len(), 2);
        assert!(quarantined.iter().any(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("pre-commit")
                && fs::read_to_string(path)
                    .unwrap()
                    .contains("foreign lefthook fallback")
        }));
        assert!(quarantined.iter().any(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("unknown-manager-hook")
        }));
        let hook_dir_text = hooks_dir.display().to_string();
        let warning_count = quarantine_test_logs()
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains(&hook_dir_text))
            .count();
        assert_eq!(warning_count, 1, "the contamination sweep did not log once");

        fs::write(hooks_dir.join("another-foreign-hook"), "foreign again\n").unwrap();
        ensure_managed_git_hooks(&hooks_dir).unwrap();
        let warning_count = quarantine_test_logs()
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains(&hook_dir_text))
            .count();
        assert_eq!(
            warning_count, 1,
            "quarantine warnings were not rate-limited"
        );
    }

    #[cfg(unix)]
    #[test]
    fn quarantine_content_guard_detects_a_one_byte_managed_hook_mutation() {
        let temp = tempfile::tempdir().unwrap();
        // Contaminating the shared per-user set would disturb concurrently
        // running tests, so this exercises a private copy of the same layout.
        let hooks_dir = temp
            .path()
            .join(GIT_HOOKS_DIR_NAME)
            .join(&managed_git_hook_set().key);
        ensure_managed_git_hooks(&hooks_dir).unwrap();
        assert!(!hooks_dir.join(GIT_HOOKS_QUARANTINE_DIR_NAME).exists());

        let hook = hooks_dir.join("commit-msg");
        let mut mutated = fs::read(&hook).unwrap();
        mutated.push(b' ');
        fs::write(&hook, mutated).unwrap();
        ensure_managed_git_hooks(&hooks_dir).unwrap();

        let quarantine = hooks_dir.join(GIT_HOOKS_QUARANTINE_DIR_NAME);
        assert_eq!(fs::read_dir(quarantine).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(hook).unwrap(),
            managed_git_hook_contents("commit-msg")
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_hooks_path_without_a_hook_does_not_reenter_the_dispatcher() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        run_git(
            &repo,
            &["config", "core.hooksPath", ".githooks"],
            &HashMap::new(),
        );
        fs::create_dir_all(repo.join(".githooks")).unwrap();
        let environment = co_author_environment(&storage);

        let output = run_git_with_timeout(
            &repo,
            &["commit", "--quiet", "-m", "no repository hook"],
            &environment,
            HOOK_REENTRY_GUARD,
        );

        assert!(
            output.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_hooks_path_pointing_to_managed_directory_does_not_reenter() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        let environment = co_author_environment(&storage);
        let managed = managed_git_hooks_dir(&storage);
        run_git(
            &repo,
            &["config", "core.hooksPath", managed.to_str().unwrap()],
            &HashMap::new(),
        );

        let output = run_git_with_timeout(
            &repo,
            &["commit", "--quiet", "-m", "self guard"],
            &environment,
            HOOK_REENTRY_GUARD,
        );

        assert!(
            output.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_hooks_chaining_back_to_dispatcher_finish_add_and_commit() {
        assert_worktree_hook_chain(false);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_dispatchers_are_refreshed_before_worktree_add_and_commit() {
        assert_worktree_hook_chain(true);
    }

    #[cfg(unix)]
    fn legacy_dispatcher(hook: &str) -> String {
        // The unguarded resolver/exec shape that worktree managers captured in
        // older AFT versions. Keep it independent of the current template.
        format!("{}hook_name={hook}\nrepo_root=$(git rev-parse --show-toplevel 2>/dev/null || :)\nfor scope in --worktree --local --global --system; do\n  configured_hooks=$(git config \"$scope\" --get core.hooksPath 2>/dev/null || :)\n  if [ -n \"$configured_hooks\" ]; then\n    candidate=\"$configured_hooks/$hook_name\"\n    if [ -x \"$candidate\" ] && ! [ \"$candidate\" -ef \"$0\" ]; then exec \"$candidate\" \"$@\"; fi\n    exit 0\n  fi\ndone\nexit 0\n", std::str::from_utf8(MANAGED_HOOK_HEADER).unwrap())
    }

    #[cfg(unix)]
    fn assert_worktree_hook_chain(legacy: bool) {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        initialize_repo(&repo);
        run_git(
            &repo,
            &["commit", "--allow-empty", "-m", "initial"],
            &HashMap::new(),
        );
        run_git(
            &repo,
            &["config", "extensions.worktreeConfig", "true"],
            &HashMap::new(),
        );
        let worktree = temp.path().join("linked");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "worker",
                worktree.to_str().unwrap(),
            ],
            &HashMap::new(),
        );
        let cache = temp.path().join("git-hooks");
        let managed = cache.join(&managed_git_hook_set().key);
        let original = if legacy {
            cache.join("11111111111111111111111111111111")
        } else {
            managed.clone()
        };
        if legacy {
            fs::create_dir_all(&original).unwrap();
            for hook in ["post-index-change", PREPARE_COMMIT_MSG] {
                write_executable(&original.join(hook), &legacy_dispatcher(hook));
            }
        }
        ensure_managed_git_hooks(&managed).unwrap();
        let environment = HashMap::from([
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "core.hooksPath".into()),
            (
                "GIT_CONFIG_VALUE_0".into(),
                managed.to_string_lossy().into_owned(),
            ),
            (GIT_CO_AUTHOR_ENV.into(), TEST_CO_AUTHOR.into()),
        ]);
        let hooks = temp.path().join("mason-hooks");
        fs::create_dir(&hooks).unwrap();
        let calls = temp.path().join("calls");
        for hook in ["post-index-change", PREPARE_COMMIT_MSG] {
            // A worktree manager can record the ambient command-scope path as
            // its original hooks directory, then chain back to the dispatcher.
            write_executable(&hooks.join(hook), &format!(
                "#!/bin/sh\nprintf '%s\\n' '{hook}' >> '{}'\nhook='{}'\nif test -x \"$hook\"; then exec \"$hook\" \"$@\"; fi\nexit 0\n",
                calls.display(), original.join(hook).display()
            ));
            write_executable(
                &repo.join(".git/hooks").join(hook),
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' 'native-{hook}' >> '{}'\nexec '{}' \"$@\"\n",
                    calls.display(),
                    original.join(hook).display()
                ),
            );
        }
        run_git(
            &worktree,
            &[
                "config",
                "--worktree",
                "core.hooksPath",
                hooks.to_str().unwrap(),
            ],
            &HashMap::new(),
        );
        fs::write(worktree.join("data"), "delivery\n").unwrap();
        for args in [&["add", "-A"][..], &["commit", "-m", "delivery"][..]] {
            let output = run_git_with_timeout(&worktree, args, &environment, HOOK_REENTRY_GUARD);
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_single_co_author_message(&commit_message(&worktree), "delivery");
        let calls = fs::read_to_string(calls).unwrap();
        assert!(calls.lines().any(|line| line == "post-index-change"));
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == PREPARE_COMMIT_MSG)
                .count(),
            1
        );
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == "native-prepare-commit-msg")
                .count(),
            1
        );
        assert!(calls.lines().any(|line| line == "native-post-index-change"));
    }

    #[cfg(unix)]
    #[test]
    fn legacy_refresh_tightens_owned_modes_and_never_rewrites_foreign_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("git-hooks");
        let old = root.join("22222222222222222222222222222222");
        fs::create_dir_all(&old).unwrap();
        let owned = old.join("post-index-change");
        write_executable(&owned, &legacy_dispatcher("post-index-change"));
        fs::set_permissions(&owned, fs::Permissions::from_mode(0o750)).unwrap();
        let before = fs::metadata(&owned).unwrap();
        let foreign = old.join("pre-commit");
        write_executable(&foreign, "#!/bin/sh\nprintf 'user-owned hook\\n'\n");
        let foreign_bytes = fs::read(&foreign).unwrap();
        let foreign_inode = fs::metadata(&foreign).unwrap().ino();
        let unkeyed = root.join("user-hooks");
        fs::create_dir(&unkeyed).unwrap();
        let copied_header = unkeyed.join("post-index-change");
        fs::write(&copied_header, legacy_dispatcher("post-index-change")).unwrap();
        let unkeyed_bytes = fs::read(&copied_header).unwrap();
        let link = old.join("post-commit");
        std::os::unix::fs::symlink(&foreign, &link).unwrap();

        ensure_managed_git_hooks(&root.join(&managed_git_hook_set().key)).unwrap();
        assert_eq!(
            fs::read_to_string(&owned).unwrap(),
            managed_git_hook_contents("post-index-change")
        );
        let after = fs::metadata(&owned).unwrap();
        assert_ne!(
            before.ino(),
            after.ino(),
            "refresh must publish a new inode atomically"
        );
        assert_eq!(after.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read(&foreign).unwrap(), foreign_bytes);
        assert_eq!(fs::metadata(&foreign).unwrap().ino(), foreign_inode);
        assert_eq!(fs::read(&copied_header).unwrap(), unkeyed_bytes);
        assert_eq!(fs::read_link(&link).unwrap(), foreign);
        assert_eq!(
            refresh_legacy_git_hooks(&root, Duration::from_secs(2))
                .unwrap()
                .rewritten,
            0
        );
    }

    fn create_hook_set_directories(root: &Path, count: usize) {
        for index in 0..count {
            fs::create_dir(root.join(format!("{index:0width$x}", width = GIT_HOOK_SET_KEY_LEN)))
                .unwrap();
        }
    }

    #[test]
    fn legacy_refresh_does_not_count_unrelated_entries() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..270 {
            fs::write(temp.path().join(format!("foreign-{index}")), "not a hook").unwrap();
        }
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert_eq!(report.entries_examined, 270);
        assert!(!report.bounded);
    }

    #[test]
    fn legacy_refresh_bounds_only_unvisited_hook_set_directories() {
        let temp = tempfile::tempdir().unwrap();
        create_hook_set_directories(temp.path(), LEGACY_HOOK_DIRECTORY_SCAN_LIMIT);
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert!(
            !report.bounded,
            "a complete scan at the limit is not bounded"
        );

        let temp = tempfile::tempdir().unwrap();
        create_hook_set_directories(temp.path(), LEGACY_HOOK_DIRECTORY_SCAN_LIMIT + 1);
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert!(report.bounded);
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert!(
            !report.bounded,
            "the iterator cap must preserve completed directories"
        );
        let report = refresh_legacy_git_hooks(temp.path(), Duration::ZERO).unwrap();
        assert!(
            !report.bounded,
            "recorded directories must not count against the iterator cap"
        );
    }

    #[test]
    fn legacy_refresh_obeys_its_deadline() {
        let temp = tempfile::tempdir().unwrap();
        create_hook_set_directories(temp.path(), 1);
        let report = refresh_legacy_git_hooks(temp.path(), Duration::ZERO).unwrap();
        assert_eq!(report.entries_examined, 1);
        assert!(report.bounded);
    }

    #[cfg(unix)]
    fn populated_legacy_hook_cache(root: &Path, count: usize) {
        create_hook_set_directories(root, count);
        for index in 0..count {
            let directory = root.join(format!("{index:0width$x}", width = GIT_HOOK_SET_KEY_LEN));
            for name in MANAGED_GIT_HOOK_NAMES {
                write_executable(&directory.join(name), &legacy_dispatcher(name));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_refresh_records_upgrades_and_known_sets_read_zero_hook_contents() {
        let temp = tempfile::tempdir().unwrap();
        populated_legacy_hook_cache(temp.path(), 7);
        let managed = temp.path().join(&managed_git_hook_set().key);
        ensure_managed_git_hooks(&managed).unwrap();
        for index in 0..7 {
            let directory = temp
                .path()
                .join(format!("{index:0width$x}", width = GIT_HOOK_SET_KEY_LEN));
            for (name, contents) in &managed_git_hook_set().hooks {
                assert_eq!(fs::read(directory.join(name)).unwrap(), contents.as_bytes());
            }
        }
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert_eq!(
            report.hooks_examined, 0,
            "known hook sets must not reread contents"
        );
        let report = refresh_legacy_git_hooks(temp.path(), Duration::ZERO).unwrap();
        assert!(
            !report.bounded,
            "known-good stats may exceed the time budget"
        );
        ensure_managed_git_hooks(&managed).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn legacy_refresh_expired_budget_persists_progress_and_next_launch_finishes() {
        let temp = tempfile::tempdir().unwrap();
        populated_legacy_hook_cache(temp.path(), 3);
        let first =
            refresh_legacy_git_hooks_until(temp.path(), |report| report.hooks_examined >= 5)
                .unwrap();
        assert!(first.bounded);
        assert_eq!(first.hooks_examined, 5);
        assert_eq!(first.rewritten, 5);
        let second = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert!(!second.bounded);
        assert_eq!(
            second.hooks_examined,
            3 * MANAGED_GIT_HOOK_NAMES.len() - 5,
            "verified progress must survive a bounded launch"
        );
        assert_eq!(second.rewritten, 3 * MANAGED_GIT_HOOK_NAMES.len() - 5);
        ensure_managed_git_hooks(&temp.path().join(&managed_git_hook_set().key)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn legacy_refresh_changed_recorded_hook_is_reexamined_and_upgraded() {
        let temp = tempfile::tempdir().unwrap();
        populated_legacy_hook_cache(temp.path(), 2);
        refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        let path = temp
            .path()
            .join(format!("{:0width$x}", 0, width = GIT_HOOK_SET_KEY_LEN))
            .join("pre-commit");
        write_executable(&path, &legacy_dispatcher("pre-commit"));
        let report = refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        assert_eq!(report.rewritten, 1);
        assert_eq!(
            fs::read(&path).unwrap(),
            managed_git_hook_contents("pre-commit").as_bytes()
        );
        assert_eq!(
            report.hooks_examined,
            MANAGED_GIT_HOOK_NAMES.len(),
            "only the changed directory should be reread"
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_refresh_state_is_private_and_invalid_state_is_reverified() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        populated_legacy_hook_cache(temp.path(), 1);
        refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30)).unwrap();
        let state_path = temp.path().join(LEGACY_HOOK_STATE_FILE);
        assert_eq!(
            fs::metadata(&state_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        state["dispatcher_key"] = serde_json::json!("obsolete dispatcher");
        fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(
            refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30))
                .unwrap()
                .hooks_examined,
            MANAGED_GIT_HOOK_NAMES.len()
        );
        fs::write(&state_path, "{interrupted state").unwrap();
        assert_eq!(
            refresh_legacy_git_hooks(temp.path(), Duration::from_secs(30))
                .unwrap()
                .hooks_examined,
            MANAGED_GIT_HOOK_NAMES.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_legacy_refresh_refuses_to_launch_with_unvisited_dispatchers() {
        let temp = tempfile::tempdir().unwrap();
        create_hook_set_directories(temp.path(), LEGACY_HOOK_DIRECTORY_SCAN_LIMIT + 1);
        let entered = temp.path().join("old-resolver-entered");
        for index in 0..=LEGACY_HOOK_DIRECTORY_SCAN_LIMIT {
            let path = temp
                .path()
                .join(format!("{index:0width$x}", width = GIT_HOOK_SET_KEY_LEN))
                .join("pre-commit");
            write_executable(
                &path,
                &format!(
                    "{}printf entered > '{}'\n{}",
                    std::str::from_utf8(MANAGED_HOOK_HEADER).unwrap(),
                    entered.display(),
                    legacy_dispatcher("pre-commit")
                ),
            );
        }
        let result = ensure_managed_git_hooks(&temp.path().join(&managed_git_hook_set().key));
        let unvisited = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("pre-commit"))
            .find(|path| fs::read_to_string(path).is_ok_and(|body| body.contains("printf entered")))
            .expect("the bounded scan must leave an old resolver unvisited");
        // A child may run only after ensure_managed_git_hooks succeeds. Execute
        // an unvisited hook on success: its marker detects an unsafe launch
        // without waiting for the old resolver to get stuck in a hook chain.
        if result.is_ok() {
            assert!(Command::new("sh")
                .arg(unvisited)
                .status()
                .unwrap()
                .success());
        }
        assert!(
            !entered.exists(),
            "a launched child entered an unvisited old resolver"
        );
        let error = result.unwrap_err();
        let report_entries = error
            .split("after ")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        assert_eq!(error, format!("AFT Git hooks refresh was bounded after {report_entries} cache entries; retry refresh or remove unused AFT hook cache directories in {}", temp.path().display()));
        // The second launch skips recorded directories and upgrades the rest.
        ensure_managed_git_hooks(&temp.path().join(&managed_git_hook_set().key)).unwrap();
    }

    #[test]
    fn managed_hook_set_verification_read_only_cost() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join(&managed_git_hook_set().key);
        ensure_managed_git_hooks(&directory).unwrap();
        let expected = &managed_git_hook_set().hooks;
        let iterations = 100;
        let started = Instant::now();
        for _ in 0..iterations {
            quarantine_foreign_hook_entries(&directory, expected).unwrap();
            for (name, contents) in expected {
                write_hook_if_changed(&directory.join(name), contents.as_bytes()).unwrap();
            }
        }
        let elapsed = started.elapsed();
        eprintln!("managed-set read-only verification: {iterations} iterations, {} hooks, {} content reads per iteration, {:.3} ms total, {:.3} ms/launch", expected.len(), expected.len() * 2, elapsed.as_secs_f64() * 1000.0, elapsed.as_secs_f64() * 1000.0 / f64::from(iterations));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_output_capture_does_not_wait_for_resolver_descendants() {
        use std::process::Stdio;

        let scratch = Path::new(crate::test_support::manifest_dir()).join("../../target");
        fs::create_dir_all(&scratch).unwrap();
        let temp = tempfile::tempdir_in(scratch).unwrap();
        let git = temp.path().join("git");
        let hook = temp.path().join("post-index-change");
        let output = temp.path().join("output");
        let generated = with_ten_second_watchdog("post-index-change");
        let bounded = generated.split("\nprobe_value()").next().unwrap();
        write_executable(
            &hook,
            &format!(
                "{bounded}\nvalue=$(bounded_probe git)\nstatus=$?\nprintf '%s' \"$value\" > \"$AFT_TEST_OUTPUT\"\nexit \"$status\"\n"
            ),
        );

        for (finish, expected, allowance) in [
            ("exit 0", 0, Duration::from_secs(6)),
            ("wait", 124, Duration::from_secs(15)),
        ] {
            // A resolver can leave a child holding stdout after it exits or is
            // killed. Waiting for that pipe's EOF would outlive the watchdog.
            write_executable(
                &git,
                &format!("#!/bin/sh\nsleep 60 &\nprintf 'probe-output\\n'\n{finish}\n"),
            );
            let mut command = Command::new("/bin/sh");
            command
                .arg(&hook)
                .env("AFT_TEST_OUTPUT", &output)
                .env("TMPDIR", temp.path())
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        temp.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::bash_background::process::start_new_session(&mut command);
            let mut child = command.spawn().unwrap();
            let session = child.id();
            let deadline = Instant::now() + allowance;
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break Some(status);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            // The mock's detached child is deliberately longer-lived than the
            // deadline. Reap the whole test session even on the failure path.
            unsafe { libc::kill(-(session as libc::pid_t), libc::SIGKILL) };
            child.wait().unwrap();
            assert!(
                status.is_some(),
                "resolver descendant held captured stdout beyond {allowance:?}: {finish}"
            );
            assert_eq!(status.unwrap().code(), Some(expected), "{finish}");
            assert_eq!(fs::read_to_string(&output).unwrap(), "probe-output");
            assert!(fs::read_dir(temp.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("aft-git-probe.")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_fails_closed_when_probe_capture_cannot_be_created() {
        let temp = tempfile::tempdir().unwrap();
        let hook = temp.path().join("post-index-change");
        write_executable(&hook, &managed_git_hook_contents("post-index-change"));
        let output = Command::new("/bin/sh")
            .arg(&hook)
            .env("TMPDIR", temp.path().join("missing"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("could not capture resolver output"),
            "{output:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_bounds_its_probes_and_does_not_feed_them_hook_stdin() {
        use std::process::Stdio;

        let temp = tempfile::tempdir().unwrap();
        let hook = temp.path().join("post-index-change");
        write_executable(&hook, &with_ten_second_watchdog("post-index-change"));
        let git = temp.path().join("git");
        for body in [
            "#!/bin/sh\nread value\nprintf 'probe read stdin\\n' >&2\n",
            "#!/bin/sh\nexec sleep 60\n",
        ] {
            write_executable(&git, body);
            let mut command = Command::new(&hook);
            command
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        temp.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::bash_background::process::start_new_session(&mut command);
            let mut child = command.spawn().unwrap();
            // Keep the writer open: a probe that inherits hook stdin cannot
            // finish its read, even though it was not given any input.
            let input = child.stdin.take().unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    crate::bash_background::process::terminate_process(&mut child);
                    panic!("dispatcher probe waited beyond its deadline: {body}");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            drop(input);
            if body.contains("sleep") {
                assert!(!status.success(), "a stalled resolver must fail closed");
            } else {
                assert!(status.success());
            }
        }
    }

    #[cfg(unix)]
    struct DispatcherProcessFixture {
        temp: tempfile::TempDir,
        sessions: Vec<u32>,
        initial_pids: HashSet<u32>,
    }

    #[cfg(unix)]
    fn dispatcher_process_snapshot() -> Vec<(u32, u32, String)> {
        let output = Command::new("ps")
            .args(["-axo", "pid=,ppid=,pgid=,sess=,stat=,command="])
            .output()
            .unwrap();
        assert!(output.status.success(), "ps failed: {output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let mut columns = line.split_whitespace();
                let pid = columns.next()?.parse().ok()?;
                columns.next()?; // Parent PID is retained in the diagnostic line.
                let pgid = columns.next()?.parse().ok()?;
                columns.next()?; // macOS reports an opaque session identifier.
                let state = columns.next()?;
                // Zombies cannot run or retain a cwd. Their eventual reaping by
                // init is outside the dispatcher's control after a hook SIGKILL.
                (!state.starts_with('Z')).then(|| (pid, pgid, line.to_owned()))
            })
            .collect()
    }

    #[cfg(unix)]
    impl DispatcherProcessFixture {
        fn new(git_body: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path().join("repo");
            assert!(Command::new("git")
                .args(["-c", "core.hooksPath=/dev/null", "init", "--quiet"])
                .arg(&repo)
                .status()
                .unwrap()
                .success());
            write_executable(&temp.path().join("git"), git_body);
            Self {
                temp,
                sessions: Vec::new(),
                initial_pids: dispatcher_process_snapshot()
                    .into_iter()
                    .map(|(pid, _, _)| pid)
                    .collect(),
            }
        }

        fn spawn(&mut self, contents: &str) -> std::process::Child {
            use std::process::Stdio;

            let hook = self.temp.path().join("post-index-change");
            write_executable(&hook, contents);
            // Every invocation has a fresh session/process group. POSIX sh does
            // not enable job control here, so all descendants (including ones
            // reparented to init) keep this group. This scopes ps to processes
            // started by the test without relying on command names or PPIDs.
            let mut command = Command::new("/bin/sh");
            command
                .arg(&hook)
                .current_dir(self.temp.path().join("repo"))
                .env("AFT_TEST_REPO", self.temp.path().join("repo"))
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        self.temp.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::bash_background::process::start_new_session(&mut command);
            let child = command.spawn().unwrap();
            self.sessions.push(child.id());
            child
        }

        fn remaining_processes(&self) -> Vec<String> {
            dispatcher_process_snapshot()
                .into_iter()
                .filter(|(pid, pgid, _)| {
                    !self.initial_pids.contains(pid) && self.sessions.contains(pgid)
                })
                .map(|(_, _, line)| line)
                .collect()
        }

        fn assert_drained(&self, allowance: Duration) {
            let deadline = Instant::now() + allowance;
            loop {
                let remaining = self.remaining_processes();
                if remaining.is_empty() {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "dispatcher left live descendants (pid ppid pgid sess stat command):\n{}",
                    remaining.join("\n")
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn wait(child: &mut std::process::Child, allowance: Duration) -> std::process::ExitStatus {
            let deadline = Instant::now() + allowance;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
                if Instant::now() >= deadline {
                    let remaining: Vec<_> = dispatcher_process_snapshot()
                        .into_iter()
                        .filter(|(_, pgid, _)| *pgid == child.id())
                        .map(|(pid, _, line)| {
                            #[cfg(target_os = "linux")]
                            {
                                let status = fs::read_to_string(format!("/proc/{pid}/status"))
                                    .unwrap_or_default();
                                let signals: Vec<_> = status
                                    .lines()
                                    .filter(|line| line.starts_with("Sig"))
                                    .collect();
                                format!("{line}\n{}", signals.join("\n"))
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                let _ = pid;
                                line
                            }
                        })
                        .collect();
                    crate::bash_background::process::terminate_process(child);
                    panic!(
                        "dispatcher exceeded {allowance:?} (pid ppid pgid sess stat command):\n{}",
                        remaining.join("\n")
                    );
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[cfg(unix)]
    impl Drop for DispatcherProcessFixture {
        fn drop(&mut self) {
            // A failing orphan assertion must not itself leave test processes.
            for &session in &self.sessions {
                unsafe { libc::kill(-(session as libc::pid_t), libc::SIGKILL) };
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_fast_probes_leave_no_orphan_processes() {
        let mut fixture = DispatcherProcessFixture::new(
            "#!/bin/sh\ncase $1 in\nrev-parse) printf '%s\\n' \"$AFT_TEST_REPO\";;\nconfig) printf '%s\\n' \"$AFT_TEST_REPO/missing-hooks\";;\nesac\n",
        );
        let hook = managed_git_hook_contents("post-index-change");
        // A loaded runner can delay a healthy hook for more than two seconds.
        // Allow scheduling slack, but stay below the 30-second watchdog so a
        // stuck fast probe cannot pass merely by waiting for its timer to expire.
        let fast_probe_allowance = Duration::from_secs(6);
        let mut longest_dispatch = Duration::ZERO;
        for _ in 0..200 {
            let start = Instant::now();
            let mut child = fixture.spawn(&hook);
            assert!(DispatcherProcessFixture::wait(&mut child, fast_probe_allowance).success());
            longest_dispatch = longest_dispatch.max(start.elapsed());
        }
        println!("200 fast dispatches; longest dispatch: {longest_dispatch:?}");
        // Model scheduler latency without generating CPU load. This delay is
        // before any probe/watchdog starts, so it cannot mask a leaked timer.
        let slow_start = hook.replacen("#!/bin/sh", "#!/bin/sh\n/bin/sleep 3", 1);
        let mut child = fixture.spawn(&slow_start);
        assert!(DispatcherProcessFixture::wait(&mut child, fast_probe_allowance).success());
        // Delay after backgrounding the timer so the probe finishes before
        // timer_pid is published. The delay is synchronous, so $! still names the
        // timer child. The loop above checks 200 unmodified fast dispatches; this
        // invocation additionally checks cancellation during PID publication.
        let delayed = hook.replace(
            "( exec sleep 30 ) 3>&- &",
            "( exec sleep 30 ) 3>&- &\n    /bin/sleep 0.05",
        );
        assert_ne!(hook, delayed, "test delay must reach the real watchdog");
        let mut child = fixture.spawn(&delayed);
        assert!(DispatcherProcessFixture::wait(&mut child, fast_probe_allowance).success());
        // Give exiting children scheduling slack, not enough time for an orphan
        // sleep 30 from the final publication-window probe to expire naturally.
        fixture.assert_drained(Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_cancels_a_timer_that_ignores_term() {
        let mut fixture = DispatcherProcessFixture::new(&format!(
            "#!/bin/sh\n{}\n",
            crate::test_gate::gate("\"$AFT_TEST_REPO/timer-ready\"", "/bin/sleep 0.01")
        ));
        // TERM sent between fork and exec can be consumed by the timer child's
        // inherited shell trap. Model an equally unresponsive timer explicitly,
        // and let the probe finish only after that timer is known to be running.
        write_executable(
            &fixture.temp.path().join("sleep"),
            "#!/bin/sh\ntrap '' TERM\n: > \"$AFT_TEST_REPO/timer-ready\"\nexec /bin/sleep \"$@\"\n",
        );
        let hook = managed_git_hook_contents("post-index-change");
        let bounded = hook.split("\nprobe_value()").next().unwrap();
        let mut child = fixture.spawn(&format!("{bounded}\nbounded_probe git\nexit \"$?\"\n"));
        assert!(DispatcherProcessFixture::wait(&mut child, Duration::from_secs(6)).success());
        fixture.assert_drained(Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_timer_exec_leaves_no_intermediate_shell_child() {
        let mut fixture = DispatcherProcessFixture::new(&format!(
            "#!/bin/sh\n{}\n",
            crate::test_gate::gate("\"$AFT_TEST_REPO/timer-ready\"", "/bin/sleep 0.01")
        ));
        write_executable(
            &fixture.temp.path().join("sleep"),
            "#!/bin/sh\n: > \"$AFT_TEST_REPO/timer-ready\"\nexec /bin/sleep \"$@\"\n",
        );
        let hook = managed_git_hook_contents("post-index-change");
        // Delay the timer child before exec to model scheduling after fork. A
        // trailing command prevents shells from implicitly exec'ing the last
        // command: only the dispatcher's explicit exec can replace this shell.
        // The probe waits for the sleep wrapper so cancellation cannot precede
        // the fork of the real timer in a dispatcher that omits exec.
        let delayed = hook
            .replace("    ( ", "    ( /bin/sleep 0.05; ")
            .replace("sleep 30 ) 3>&- &", "sleep 30; : ) 3>&- &");
        assert_ne!(hook, delayed, "test delay must reach the real timer child");
        let bounded = delayed.split("\nprobe_value()").next().unwrap();
        let mut child = fixture.spawn(&format!("{bounded}\nbounded_probe git\nexit \"$?\"\n"));
        assert!(DispatcherProcessFixture::wait(&mut child, Duration::from_secs(2)).success());
        fixture.assert_drained(Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_waits_for_timer_pid_before_cancelling() {
        let mut fixture = DispatcherProcessFixture::new(&format!(
            "#!/bin/sh\n{}\n",
            crate::test_gate::gate("\"$AFT_TEST_REPO/timer-ready\"", "/bin/sleep 0.01")
        ));
        write_executable(
            &fixture.temp.path().join("sleep"),
            "#!/bin/sh\n: > \"$AFT_TEST_REPO/timer-ready\"\nexec /bin/sleep \"$@\"\n",
        );
        let hook = managed_git_hook_contents("post-index-change");
        // Let the probe finish while the watchdog has forked the timer but has
        // not published timer_pid. Cancellation must wait for the correct PID.
        let delayed = hook.replace(
            "( exec sleep 30 ) 3>&- &",
            "( exec sleep 30 ) 3>&- &\n    /bin/sleep 0.1",
        );
        assert_ne!(
            hook, delayed,
            "test delay must precede timer PID publication"
        );
        let bounded = delayed.split("\nprobe_value()").next().unwrap();
        let mut child = fixture.spawn(&format!("{bounded}\nbounded_probe git\nexit \"$?\"\n"));
        assert!(DispatcherProcessFixture::wait(&mut child, Duration::from_secs(2)).success());
        fixture.assert_drained(Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_cancellation_survives_term_suppressed_during_timer_fork() {
        let mut fixture = DispatcherProcessFixture::new(&format!(
            "#!/bin/sh\n{}\n",
            crate::test_gate::gate("\"$AFT_TEST_REPO/timer-ready\"", "/bin/sleep 0.01")
        ));
        write_executable(
            &fixture.temp.path().join("sleep"),
            "#!/bin/sh\n: > \"$AFT_TEST_REPO/timer-ready\"\nexec /bin/sleep \"$@\"\n",
        );
        let hook = managed_git_hook_contents("post-index-change");
        // Suppress TERM before the timer fork so sleep inherits an ignored
        // signal. Cancellation must still kill it rather than leave a live
        // timer until the deadline.
        let suppressed = hook.replace(
            "( exec sleep 30 ) 3>&- &",
            "trap '' TERM\n    ( exec sleep 30 ) 3>&- &",
        );
        assert_ne!(hook, suppressed, "test must suppress TERM in the watchdog");
        let bounded = suppressed.split("\nprobe_value()").next().unwrap();
        let mut child = fixture.spawn(&format!("{bounded}\nbounded_probe git\nexit \"$?\"\n"));
        assert!(DispatcherProcessFixture::wait(&mut child, Duration::from_secs(2)).success());
        fixture.assert_drained(Duration::from_secs(2));
    }

    /// The dispatcher with a shorter watchdog, so that a test of its expiry
    /// need not wait for the real 30 seconds.
    #[cfg(unix)]
    fn with_ten_second_watchdog(hook_name: &str) -> String {
        let hook = managed_git_hook_contents(hook_name);
        let shortened = hook.replace("( exec sleep 30 )", "( exec sleep 10 )");
        assert_ne!(hook, shortened, "the real watchdog waits 30 seconds");
        shortened
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_names_the_wait_and_the_next_step_when_git_does_not_answer() {
        let mut fixture = DispatcherProcessFixture::new("#!/bin/sh\nexec sleep 600\n");
        let hook = managed_git_hook_contents("prepare-commit-msg");
        // The wait is stated in the text, so the timer itself is pinned here
        // and only then shortened.
        let shortened = hook.replace("( exec sleep 30 )", "( exec sleep 1 )");
        assert_ne!(hook, shortened, "the real watchdog waits 30 seconds");
        let stderr = fixture.temp.path().join("stderr");
        let shortened = shortened.replacen(
            "#!/bin/sh",
            &format!("#!/bin/sh\nexec 2>'{}'", stderr.display()),
            1,
        );
        let mut child = fixture.spawn(&shortened);
        assert_eq!(
            DispatcherProcessFixture::wait(&mut child, Duration::from_secs(16)).code(),
            Some(1)
        );
        assert_eq!(
            fs::read_to_string(stderr).unwrap(),
            "AFT stopped this Git command: Git didn't answer within 30 seconds when AFT looked for the repository's prepare-commit-msg hook. Run it again.\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_deadline_probe_returns_124_without_orphan_processes() {
        let mut fixture = DispatcherProcessFixture::new("#!/bin/sh\nexec sleep 600\n");
        // Exercise the exact generated function independently of probe_value,
        // whose caller deliberately converts a timeout into hook failure (1).
        let hook = with_ten_second_watchdog("post-index-change");
        let bounded = hook.split("\nprobe_value()").next().unwrap();
        let mut child = fixture.spawn(&format!("{bounded}\nbounded_probe git\nexit \"$?\"\n"));
        assert_eq!(
            DispatcherProcessFixture::wait(&mut child, Duration::from_secs(16)).code(),
            Some(124)
        );
        fixture.assert_drained(Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn dispatcher_sigkilled_hook_descendants_exit_within_deadline() {
        let mut fixture = DispatcherProcessFixture::new("#!/bin/sh\nexec sleep 600\n");
        let mut child = fixture.spawn(&with_ten_second_watchdog("post-index-change"));
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if fixture
                .remaining_processes()
                .iter()
                .any(|line| line.ends_with("sleep 600"))
            {
                break;
            }
            assert!(Instant::now() < deadline, "stalled probe was not reached");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Kill only the hook PID, not its session, to model an outside caller
        // that cannot run a shell trap. The surviving watchdog must still end
        // the stalled probe and then exit within its original ten-second bound.
        child.kill().unwrap();
        assert!(!DispatcherProcessFixture::wait(&mut child, Duration::from_secs(6)).success());
        fixture.assert_drained(Duration::from_secs(12));
    }

    #[cfg(unix)]
    #[test]
    fn bare_dispatcher_uses_native_hooks_after_the_toplevel_probe_reports_128() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("bare.git");
        fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--bare", "--quiet"], &HashMap::new());
        let marker = repo.join("native-hook-argument");
        write_executable(
            &repo.join("hooks/post-update"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" > '{}'\n",
                marker.display()
            ),
        );
        let mut environment = co_author_environment(temp.path());
        environment.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
        environment.insert("GIT_CONFIG_SYSTEM".into(), "/dev/null".into());
        let managed = PathBuf::from(&environment["GIT_CONFIG_VALUE_0"]);
        let output = Command::new(managed.join("post-update"))
            .arg("refs/heads/main")
            .current_dir(&repo)
            .envs(&environment)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "refs/heads/main\n");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_commit_msg_adds_attribution_before_repository_hook() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        write_executable(
            &repo.join(".git/hooks/prepare-commit-msg"),
            "#!/bin/sh\ngrep -q '^Co-authored-by: Pair Agent <pair@example.test>$' \"$1\" || exit 91\nprintf '%s\\n' 'Local-Hook: after-attribution' >> \"$1\"\n",
        );

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "ordered chain"],
            &environment,
        );

        let message = commit_message(&repo);
        let co_author = message.find("Co-authored-by:").unwrap();
        let local = message.find("Local-Hook: after-attribution").unwrap();
        assert!(co_author < local);
    }

    #[cfg(unix)]
    #[test]
    fn dot_githooks_fallback_runs_when_other_candidates_are_absent() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        fs::create_dir_all(repo.join(".githooks")).unwrap();
        write_executable(
            &repo.join(".githooks/pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' invoked > dot-githooks-ran\n",
        );

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "fallback"],
            &environment,
        );

        assert_eq!(
            fs::read_to_string(repo.join("dot-githooks-ran")).unwrap(),
            "invoked\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn injected_hooks_dispatch_repository_pre_push_and_preserve_stdin() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "initial"],
            &HashMap::new(),
        );
        run_git(
            temp.path(),
            &["init", "--quiet", "--bare", remote.to_str().unwrap()],
            &HashMap::new(),
        );
        run_git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
            &HashMap::new(),
        );
        write_executable(
            &repo.join(".git/hooks/pre-push"),
            "#!/bin/sh\nprintf '%s\\n' invoked > pre-push-ran\ncat > pre-push-stdin\n",
        );

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &["push", "--quiet", "origin", "HEAD:refs/heads/main"],
            &environment,
        );

        assert_eq!(
            fs::read_to_string(repo.join("pre-push-ran")).unwrap(),
            "invoked\n"
        );
        assert!(
            fs::read_to_string(repo.join("pre-push-stdin"))
                .unwrap()
                .contains("refs/heads/main"),
            "the repository hook did not receive Git's original stdin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn injected_hooks_preserve_failing_pre_commit_exit_status() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        write_executable(
            &repo.join(".git/hooks/pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' invoked > pre-commit-ran\nexit 73\n",
        );

        let status = Command::new("git")
            .args(["commit", "--quiet", "-m", "blocked"])
            .current_dir(&repo)
            .envs(co_author_environment(&storage))
            .status()
            .unwrap();

        assert!(
            !status.success(),
            "a failing repository hook must block commit"
        );
        assert_eq!(
            fs::read_to_string(repo.join("pre-commit-ran")).unwrap(),
            "invoked\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn injected_hooks_respect_repo_local_lefthook_style_path() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        run_git(
            &repo,
            &["config", "core.hooksPath", ".lefthook"],
            &HashMap::new(),
        );
        fs::create_dir_all(repo.join(".lefthook")).unwrap();
        write_executable(
            &repo.join(".lefthook/pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' invoked > lefthook-pre-commit-ran\n",
        );

        let environment = co_author_environment(&storage);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "custom hooks path"],
            &environment,
        );

        assert_eq!(
            fs::read_to_string(repo.join("lefthook-pre-commit-ran")).unwrap(),
            "invoked\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_hook_skips_derivation_and_chains_custom_hooks_path() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        initialize_repo(&repo);
        let environment = HashMap::new();
        run_git(
            &repo,
            &["config", "core.hooksPath", ".custom-hooks"],
            &environment,
        );
        let custom_hook = repo.join(".custom-hooks/prepare-commit-msg");
        fs::create_dir_all(custom_hook.parent().unwrap()).unwrap();
        write_executable(
            &custom_hook,
            "#!/bin/sh\nprintf '%s\\n' 'Local-Hook: custom' >> \"$1\"\n",
        );

        let mut config = Config::default();
        config.github.shim = false;
        config.git.co_author = "Pair Agent <pair@example.test>".to_string();
        let mut environment = HashMap::new();
        inject(&config, &storage, &mut environment, None).unwrap();
        assert!(!environment.contains_key(GH_SHIM_BINARY_ENV));
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "explicit pair"],
            &environment,
        );

        let message = commit_message(&repo);
        assert!(message.contains("Co-authored-by: Pair Agent <pair@example.test>"));
        assert!(message.contains("Local-Hook: custom"));
    }

    #[cfg(unix)]
    #[test]
    fn worktree_scoped_hooks_path_blocks_push_in_linked_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        let storage = temp.path().join("storage");
        let worktree = temp.path().join("worktree");
        let hooks_dir = temp.path().join("worktree-hooks");

        initialize_repo(&repo);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "initial"],
            &HashMap::new(),
        );
        run_git(
            temp.path(),
            &["init", "--quiet", "--bare", remote.to_str().unwrap()],
            &HashMap::new(),
        );

        // Enable worktree-specific config isolation so that git config --worktree writes
        // to config.worktree rather than the shared repository config.
        run_git(
            &repo,
            &["config", "extensions.worktreeConfig", "true"],
            &HashMap::new(),
        );

        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                worktree.to_str().unwrap(),
                "-b",
                "worktree-branch",
            ],
            &HashMap::new(),
        );

        fs::create_dir_all(&hooks_dir).unwrap();
        write_executable(
            &hooks_dir.join("pre-push"),
            "#!/bin/sh\nprintf '%s\\n' invoked > worktree-pre-push-ran\nexit 1\n",
        );

        run_git(
            &worktree,
            &[
                "config",
                "--worktree",
                "core.hooksPath",
                hooks_dir.to_str().unwrap(),
            ],
            &HashMap::new(),
        );

        let remote_url = format!("file://{}", remote.display());
        let environment = co_author_environment(&storage);

        let output = std::process::Command::new("git")
            .args([
                "push",
                "--quiet",
                &remote_url,
                "HEAD:refs/heads/worktree-branch",
            ])
            .current_dir(&worktree)
            .envs(&environment)
            .output()
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(1),
            "worktree pre-push hook with exit 1 was not honoured; output: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            fs::read_to_string(worktree.join("worktree-pre-push-ran")).unwrap(),
            "invoked\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn global_hooks_path_is_honoured_when_repo_sets_none() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        let global_config = temp.path().join("global.gitconfig");
        let global_hooks = temp.path().join("global-hooks");

        initialize_repo(&repo);
        fs::create_dir_all(&global_hooks).unwrap();
        write_executable(
            &global_hooks.join("pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' global-ran > global-pre-commit-ran\n",
        );

        fs::write(
            &global_config,
            format!("[core]\n\thooksPath = {}\n", global_hooks.display()),
        )
        .unwrap();

        let mut environment = co_author_environment(&storage);
        environment.insert(
            "GIT_CONFIG_GLOBAL".to_string(),
            global_config.to_str().unwrap().to_string(),
        );

        let output = std::process::Command::new("git")
            .args(["commit", "--quiet", "-m", "global test"])
            .current_dir(&repo)
            .envs(&environment)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(repo.join("global-pre-commit-ran")).unwrap(),
            "global-ran\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hooks_path_precedence_worktree_beats_local_beats_global() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        let worktree = temp.path().join("worktree");
        let global_config = temp.path().join("global.gitconfig");
        let global_hooks = temp.path().join("global-hooks");
        let local_hooks = temp.path().join("local-hooks");
        let worktree_hooks = temp.path().join("worktree-hooks");

        initialize_repo(&repo);
        run_git(
            &repo,
            &["commit", "--quiet", "-m", "initial"],
            &HashMap::new(),
        );

        run_git(
            &repo,
            &["config", "extensions.worktreeConfig", "true"],
            &HashMap::new(),
        );
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                worktree.to_str().unwrap(),
                "-b",
                "wt-branch",
            ],
            &HashMap::new(),
        );

        fs::create_dir_all(&global_hooks).unwrap();
        fs::create_dir_all(&local_hooks).unwrap();
        fs::create_dir_all(&worktree_hooks).unwrap();

        write_executable(
            &global_hooks.join("pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' global > which-ran\n",
        );
        write_executable(
            &local_hooks.join("pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' local > which-ran\n",
        );
        write_executable(
            &worktree_hooks.join("pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' worktree > which-ran\n",
        );

        fs::write(
            &global_config,
            format!("[core]\n\thooksPath = {}\n", global_hooks.display()),
        )
        .unwrap();

        // 1. All three configured: worktree beats local beats global
        run_git(
            &repo,
            &[
                "config",
                "--local",
                "core.hooksPath",
                local_hooks.to_str().unwrap(),
            ],
            &HashMap::new(),
        );
        run_git(
            &worktree,
            &[
                "config",
                "--worktree",
                "core.hooksPath",
                worktree_hooks.to_str().unwrap(),
            ],
            &HashMap::new(),
        );

        let mut environment = co_author_environment(&storage);
        environment.insert(
            "GIT_CONFIG_GLOBAL".to_string(),
            global_config.to_str().unwrap().to_string(),
        );

        run_git(
            &worktree,
            &["commit", "--quiet", "--allow-empty", "-m", "test 1"],
            &environment,
        );
        assert_eq!(
            fs::read_to_string(worktree.join("which-ran")).unwrap(),
            "worktree\n"
        );

        // 2. Remove worktree setting: local beats global
        run_git(
            &worktree,
            &["config", "--worktree", "--unset", "core.hooksPath"],
            &HashMap::new(),
        );
        run_git(
            &worktree,
            &["commit", "--quiet", "--allow-empty", "-m", "test 2"],
            &environment,
        );
        assert_eq!(
            fs::read_to_string(worktree.join("which-ran")).unwrap(),
            "local\n"
        );

        // 3. Remove local setting: global wins
        run_git(
            &repo,
            &["config", "--local", "--unset", "core.hooksPath"],
            &HashMap::new(),
        );
        run_git(
            &worktree,
            &["commit", "--quiet", "--allow-empty", "-m", "test 3"],
            &environment,
        );
        assert_eq!(
            fs::read_to_string(worktree.join("which-ran")).unwrap(),
            "global\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn configured_hooks_path_replaces_default_git_dir_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let storage = temp.path().join("storage");
        let empty_hooks = temp.path().join("empty-hooks");

        initialize_repo(&repo);
        // Put a hook in .git/hooks that should NOT run when core.hooksPath is configured
        write_executable(
            &repo.join(".git/hooks/pre-commit"),
            "#!/bin/sh\nprintf '%s\\n' default-ran > default-ran\nexit 1\n",
        );

        fs::create_dir_all(&empty_hooks).unwrap();
        run_git(
            &repo,
            &[
                "config",
                "--local",
                "core.hooksPath",
                empty_hooks.to_str().unwrap(),
            ],
            &HashMap::new(),
        );

        let environment = co_author_environment(&storage);
        let output = std::process::Command::new("git")
            .args(["commit", "--quiet", "-m", "empty hooks dir"])
            .current_dir(&repo)
            .envs(&environment)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "commit should succeed without falling back to .git/hooks: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!repo.join("default-ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn scoped_git_config_reads_ignore_command_scope_hooks_path() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        initialize_repo(&repo);

        for scope in ["--worktree", "--local", "--global", "--system"] {
            let output = std::process::Command::new("git")
                .args(["config", scope, "--get", "core.hooksPath"])
                .current_dir(&repo)
                .envs([
                    ("GIT_CONFIG_COUNT", "1"),
                    ("GIT_CONFIG_KEY_0", "core.hooksPath"),
                    ("GIT_CONFIG_VALUE_0", "/managed/aft/hooks"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_CONFIG_SYSTEM", "/dev/null"),
                ])
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                !stdout.contains("/managed/aft/hooks"),
                "scope {scope} leaked command-scope core.hooksPath: {stdout}"
            );
        }
    }
}

#[cfg(test)]
mod self_referential_pin_tests {
    use super::*;

    /// A pin inside the shims dir freezes the image forever (maintain always
    /// sees link==candidate); it must refuse with deploy-path steering.
    #[test]
    fn pin_inside_shims_dir_is_refused_with_steering() {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let frozen = shims.join("gh-shim-image");
        std::fs::write(&frozen, b"x").unwrap();
        let error = reject_self_referential_pin(&frozen, &shims).unwrap_err();
        assert!(error.contains("self-referential"), "{error}");
        assert!(error.contains("deploy path"), "{error}");
    }

    /// Negative control: an external pin (the deploy path shape) passes this
    /// gate; if this fails, the guard over-rejects and no pin works at all.
    #[test]
    fn external_pin_is_not_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let deploy = dir.path().join("bin").join("ck-aft");
        std::fs::create_dir_all(deploy.parent().unwrap()).unwrap();
        std::fs::write(&deploy, b"x").unwrap();
        assert!(reject_self_referential_pin(&deploy, &shims).is_ok());
    }
}
