//! Prove which programs the bound host-lane Bash script names without running it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::bash_background::BashShell;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod authority;
#[cfg(unix)]
mod resolve;
#[cfg(unix)]
mod syntax;
#[cfg(unix)]
mod wrappers;
#[cfg(unix)]
pub(super) use wrappers::scan_children;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod writability;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use writability::analyze_for_project;

#[derive(Clone, Copy)]
pub enum ManagedPathBackend {
    Seatbelt,
    Bubblewrap,
}

/// A fresh project's complete input set, not just the active harness's
/// effective configuration. The caller must supply a current read of the owning
/// database and all task artifact roots (including layouts outside the storage
/// root).
pub struct ProjectInputs<'a> {
    pub project_root: &'a Path,
    pub tiers: &'a [aft_base::config_resolve::ConfigTier],
    pub config_mode: aft_base::config_resolve::ConfigMode<'a>,
    pub storage_root: &'a Path,
    pub task_roots: &'a [PathBuf],
    /// Roots of the other projects bound in this process. Their agents write
    /// their own roots and worktrees, so those count as write bounds here too.
    pub known_roots: &'a [PathBuf],
    pub saved: &'a aft_db::db::saved_authority::SavedAuthority,
    #[cfg(unix)]
    pub managed_path: Option<(
        &'a crate::agent_child_env::HostPathEntries,
        &'a Path,
        Option<ManagedPathBackend>,
    )>,
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn analyze_for_project(
    _command: &str,
    _shell: BashShell,
    _shell_path: &Path,
    _working_folder: &Path,
    _environment: &BTreeMap<OsString, OsString>,
    _project: ProjectInputs<'_>,
) -> Result<Analysis, NotProvable> {
    Err(NotProvable::UnsupportedPlatform)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotProvable {
    UnsupportedPlatform,
    LaunchShell,
    Locale,
    LoaderEnvironment,
    Parse,
    Construct,
    Comment,
    Assignment,
    Expansion,
    Escape,
    Redirection,
    CommandWord,
    RelativeProgram,
    Builtin,
    CdArgument,
    WorkingFolder,
    UnresolvedProgram,
    AmbiguousPath,
    ProgramPath,
    NoPrograms,
    TooManyPrograms,
    Dispatcher,
    ConflictingWrappers,
    WrapperGrammar,
    WrapperAssignment,
    FindGlob,
    FindSubstitution,
    /// A launch `PATH` entry is relative, so its meaning depends on the folder.
    RelativePathEntry,
    /// The program was typed under a name other than its canonical file name.
    RenamedProgram,
    ProgramPolicy(ProgramRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramRefusal {
    AgentWritable,
    PinOrTaskImage,
    /// The program or its write bounds could not be checked completely.
    PolicyUnavailable,
}

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Analysis {
    pub programs: BTreeSet<PathBuf>,
    pub pin_prefix: String,
}

/// Analyze the original bound bytes using the environment of the prepared task.
/// `check_program` must reject agent-writable programs and programs installed
/// in AFT's pinned-executable directory or per-task image directory. It receives
/// each resolved spelling before deduplication, including the launch shell.
/// The returned program set excludes that shell.
pub fn analyze(
    command: &str,
    shell: BashShell,
    shell_path: &Path,
    working_folder: &Path,
    environment: &BTreeMap<OsString, OsString>,
    check_program: impl FnMut(&Path, &Path) -> Result<(), ProgramRefusal>,
) -> Result<Analysis, NotProvable> {
    #[cfg(unix)]
    return resolve::analyze(
        command,
        shell,
        shell_path,
        working_folder,
        environment,
        check_program,
    );
    #[cfg(not(unix))]
    {
        let _ = (
            command,
            shell,
            shell_path,
            working_folder,
            environment,
            check_program,
        );
        Err(NotProvable::UnsupportedPlatform)
    }
}

#[cfg(unix)]
fn is_loader_key(key: &str) -> bool {
    crate::bash_env::is_preexec_hijack_env_key(key)
        || matches!(
            key,
            "PATH"
                | "BASH_CMDS"
                | "BASH_ALIASES"
                | "EXECIGNORE"
                | "CDPATH"
                | "POSIXLY_CORRECT"
                | "POSIX_PEDANTIC"
                | "DEVELOPER_DIR"
                | "SDKROOT"
                | "TOOLCHAINS"
                | "JAVA_TOOL_OPTIONS"
                | "_JAVA_OPTIONS"
                | "GIT_EXEC_PATH"
        )
}

#[cfg(all(test, unix))]
mod tests;
