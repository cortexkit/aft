//! Prove which programs the bound host-lane Bash script names without running it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::bash_background::BashShell;

#[cfg(unix)]
mod resolve;
#[cfg(unix)]
mod syntax;
#[cfg(unix)]
mod wrappers;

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
    ProgramPolicy(ProgramRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramRefusal {
    AgentWritable,
    PinOrTaskImage,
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
