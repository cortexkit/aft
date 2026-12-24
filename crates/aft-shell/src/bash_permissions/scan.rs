use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tree_sitter::{Node, Tree};

use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

use super::executable_case::{basename, host_patterns, program_name, ExecutableNames};
use super::scan_report::{self, Reason};
use super::{indirect::ShellSyntax, PermissionScanHost};

use super::{arity, Directories, PermissionAsk, PermissionKind};

type OmittedTargets = Vec<AccessGrant>;

/// What the scan before a sandbox escape found beside its asks.
#[derive(Debug, Default)]
pub struct EscapeTargets {
    /// Targets and trees for which the scan asks nothing.
    pub omitted: OmittedTargets,
    /// Trees of which a command prints only names and sizes, such as `find`.
    pub listed: OmittedTargets,
    /// Files and folders that a wildcard matched directly, without a link.
    pub matched: Vec<PathBuf>,
}

thread_local! {
    static OMITTED_TARGETS: RefCell<Option<EscapeTargets>> = const { RefCell::new(None) };
}

/// Capture the paths and recursive scopes that the ordinary asks omit. The
/// escape preflight checks these against hard floors before asking for approval.
pub fn capture_omitted_targets<T>(scan: impl FnOnce() -> T) -> (T, OmittedTargets) {
    let (result, mut targets) = capture_escape_targets(scan);
    targets.omitted.append(&mut targets.listed);
    (result, targets.omitted)
}

/// [`capture_omitted_targets`], with the targets told apart.
pub fn capture_escape_targets<T>(scan: impl FnOnce() -> T) -> (T, EscapeTargets) {
    struct Restore(Option<EscapeTargets>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OMITTED_TARGETS.replace(std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(OMITTED_TARGETS.replace(Some(EscapeTargets::default())));
    let result = scan();
    (result, OMITTED_TARGETS.replace(None).unwrap_or_default())
}

mod cd_fallback;
pub(super) mod escape_arguments;
#[cfg(unix)]
mod expanded_line;
#[cfg(unix)]
mod home_words;
#[cfg(unix)]
mod list_arguments;
mod operands;
mod process_path;
mod written_paths;
pub use escape_arguments::{
    capture_escape_argument_check, capture_escape_argument_report, capture_escape_argument_targets,
    EscapeArgumentReport,
};
#[cfg(unix)]
pub use list_arguments::capture_list_argument_targets;
pub use written_paths::{assigned_credential_env_name, written_path_targets};
mod named_directories;
pub(super) mod recursive_operands;
mod unpacked_links;
mod unreadable_paths;
use named_directories::may_name_outside_path;
pub(super) use named_directories::name_directories;
use operands::{copy_path, copy_tar_reader, file_operands, symbolic_link_path};
pub(super) use process_path::ProcessPath;

pub(super) const FILE_COMMANDS: &[&str] = &[
    "rm", "cp", "mv", "mkdir", "touch", "chmod", "chown", "chgrp", "cat", "cd", "source", ".",
    "install", "rmdir", "unlink", "shred", "truncate", "mkfifo",
];
/// Commands that make links, whose folder check reads where each link goes
/// (see `created_links::link_paths`) rather than every word as a path.
const LINK_MAKERS: &[&str] = &["ln", "link"];
const CWD_COMMANDS: &[&str] = &["cd", "pushd", "popd"];
pub const UNKNOWN_CWD_PERMISSION_REASON: &str =
    "Working directory is unknown; approve this exact command.";
/// Native file commands whose path arguments are only read. A command that
/// can modify, move or delete its arguments never gets a read exemption.
pub(super) const READ_ONLY_FILE_COMMANDS: &[&str] = &["cat"];

/// Decides whether reading one resolved out-of-root path needs no
/// external-directory ask. The hoisted bash tool passes the background-task
/// registry's exact, session-scoped artifact check here, so a session can read
/// its own task output files (which live under the AFT storage root, outside
/// every project) without a prompt whose "always allow" could never match the
/// next task's freshly named directory.
pub(super) type ReadExemption<'a> = &'a dyn Fn(&Path) -> bool;

#[derive(Debug, Clone)]
struct Part {
    text: String,
}

pub fn scan(command: &str, ctx: &dyn PermissionScanHost) -> Vec<PermissionAsk> {
    #[cfg(windows)]
    {
        let _ = (command, ctx);
        Vec::new()
    }

    #[cfg(not(windows))]
    {
        let config = ctx.config();
        if !config.bash_permissions {
            return Vec::new();
        }
        let Some(project_root) = config.project_root.clone() else {
            return Vec::new();
        };
        drop(config);

        scan_with_cwd(command, ctx, &project_root)
    }
}

pub fn scan_with_cwd(
    command: &str,
    ctx: &dyn PermissionScanHost,
    cwd: &Path,
) -> Vec<PermissionAsk> {
    let Some(project_root) = ctx.config().project_root.clone() else {
        return Vec::new();
    };
    scan_with_project_root(command, &project_root, cwd)
}

/// Scan like [`scan_with_cwd`], but let `session_id` read the stdout, stderr,
/// exit and pty files of its own background bash tasks without an
/// external-directory ask.
///
/// Ownership is decided by
/// [`crate::bash_background::BgTaskRegistry::is_session_owned_artifact_path`],
/// the same exact check the file read policy uses: the canonical
/// path must equal a registered artifact of a task owned by this session.
/// There is no `bash-tasks` prefix rule, so other sessions' artifacts and
/// unregistered files next to an artifact still ask. The exemption covers
/// only read-only uses, such as Bash's `cat` arguments and `<` input redirects
/// or PowerShell's modeled read operands. Writes still produce their own asks.
pub fn scan_with_cwd_for_session(
    command: &str,
    ctx: &dyn PermissionScanHost,
    cwd: &Path,
    session_id: &str,
) -> Vec<PermissionAsk> {
    scan_with_cwd_for_session_and_launch_env(
        command,
        ctx,
        cwd,
        session_id,
        None,
        crate::agent_child_env::bash_launch_locale_is_safe(None),
        false,
        false,
    )
}

/// Also classify local assignments using a set that includes every name the
/// launched shell may inherit. Pass `None` if the names are unknown. An
/// unsafe launch encoding makes the line unreadable without parsing it.
/// `may_use_cdpath` is true when the launched shell may get a `CDPATH` this
/// process doesn't have (the request's environment or a shell environment
/// provider).
/// `use_mxc_shell` selects the shell used by the local Windows sandbox. An
/// approved escape also pins that shell to run the command outside the sandbox.
#[allow(clippy::too_many_arguments)]
pub fn scan_with_cwd_for_session_and_launch_env(
    command: &str,
    ctx: &dyn PermissionScanHost,
    cwd: &Path,
    session_id: &str,
    launch_names: Option<&HashSet<String>>,
    safe_locale: bool,
    may_use_cdpath: bool,
    use_mxc_shell: bool,
) -> Vec<PermissionAsk> {
    let Some(project_root) = ctx.config().project_root.clone() else {
        return Vec::new();
    };
    with_launch_shell(use_mxc_shell, |syntax| {
        if !safe_locale && matches!(syntax, Some(LaunchSyntax::Posix(_))) {
            return vec![parse_failed_ask(true)];
        }
        let registry = ctx.bash_background();
        let owned_artifact =
            |path: &Path| registry.is_session_owned_artifact_path(session_id, path);
        scan_in_launch_shell(
            command,
            &project_root,
            cwd,
            Some(&owned_artifact),
            syntax,
            ExecutableNames::HOST,
            launch_names,
            may_use_cdpath || inherited_cdpath(launch_names),
        )
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum LaunchSyntax {
    Posix(ShellSyntax),
    PowerShell { legacy: bool },
}

/// Select the grammar, and keep path resolution in the same interpreter for
/// the duration of the scan.
pub(super) fn with_launch_shell<T>(
    use_mxc_shell: bool,
    scan: impl FnOnce(Option<LaunchSyntax>) -> T,
) -> T {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(shell) = crate::windows_shell::mxc::test_host::preferred_shell() {
        return with_windows_launch_shell(use_mxc_shell, Some(shell), scan);
    }
    #[cfg(windows)]
    {
        let preferred = if use_mxc_shell {
            None
        } else {
            crate::windows_shell::bash_tool_candidates(crate::bash_background::BashShell::Bash)
                .into_iter()
                .next()
        };
        with_windows_launch_shell(use_mxc_shell, preferred, scan)
    }
    #[cfg(not(windows))]
    {
        let _ = use_mxc_shell;
        scan(Some(LaunchSyntax::Posix(default_shell_syntax())))
    }
}

#[cfg(any(windows, test, feature = "test-support"))]
fn with_windows_launch_shell<T>(
    use_mxc_shell: bool,
    preferred: Option<crate::windows_shell::WindowsShell>,
    scan: impl FnOnce(Option<LaunchSyntax>) -> T,
) -> T {
    let shell = if use_mxc_shell {
        crate::windows_shell::mxc::shell_for_launch(crate::bash_background::BashShell::Bash).ok()
    } else {
        preferred
    };
    let syntax = windows_launch_syntax(shell.as_slice());
    #[cfg(windows)]
    if use_mxc_shell {
        return super::msys_path::with_launch_shell(shell.as_ref(), || scan(syntax));
    }
    scan(syntax)
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn mock_windows_old_git_with_pwsh() -> impl Drop {
    crate::windows_shell::mxc::test_host::with_old_git_and_pwsh()
}

/// The grammar of the preferred Windows shell. The command can only launch
/// in that shell. Use the PowerShell reader for pwsh and Windows PowerShell;
/// cmd and unsupported POSIX variants do not share either scanner's grammar.
#[cfg(any(windows, test, feature = "test-support"))]
pub(super) fn windows_launch_syntax(
    candidates: &[crate::windows_shell::WindowsShell],
) -> Option<LaunchSyntax> {
    use crate::windows_shell::WindowsShell;
    let path = match candidates.first()? {
        WindowsShell::Pwsh => return Some(LaunchSyntax::PowerShell { legacy: false }),
        WindowsShell::Powershell => return Some(LaunchSyntax::PowerShell { legacy: true }),
        WindowsShell::Cmd => return None,
        WindowsShell::Posix(path) => path,
    };
    let name = path.file_name()?.to_str()?;
    match program_name(name, ExecutableNames::WINDOWS).as_ref() {
        "bash" => Some(LaunchSyntax::Posix(ShellSyntax::Bash)),
        "sh" | "dash" => Some(LaunchSyntax::Posix(ShellSyntax::Posix)),
        _ => None,
    }
}

/// Scan `command` for a shell that reads it as `syntax`. Without a syntax
/// the scanner can't read any of the command, so it is unreadable as a whole.
/// `cdpath` tells whether that shell may search `CDPATH` for a relative `cd`
/// operand.
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_in_launch_shell(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    syntax: Option<LaunchSyntax>,
    names: ExecutableNames,
    launch_names: Option<&HashSet<String>>,
    cdpath: bool,
) -> Vec<PermissionAsk> {
    let syntax = match syntax {
        // The CMD fallback has no argument reader.
        None => return vec![parse_failed_ask(true)],
        Some(LaunchSyntax::Posix(syntax)) => syntax,
        Some(LaunchSyntax::PowerShell { legacy }) => {
            return super::powershell::policy::permission_asks(
                command,
                project_root,
                cwd,
                legacy,
                read_exemption,
            );
        }
    };
    scan_with_cdpath(
        command,
        project_root,
        cwd,
        read_exemption,
        syntax,
        names,
        launch_names,
        cdpath,
    )
}

/// Collect protected-path candidates from explicitly selected PowerShell, not
/// from the platform's default shell. The caller still owns its ordinary asks.
pub fn collect_powershell_escape_arguments(command: &str, cwd: &Path, project_root: Option<&Path>) {
    super::powershell::collect_escape_arguments(command, cwd, project_root);
}

#[cfg(feature = "test-support")]
pub(crate) fn scan_as_powershell_for_test(
    command: &str,
    project_root: &Path,
) -> Vec<PermissionAsk> {
    scan_in_launch_shell(
        command,
        project_root,
        project_root,
        None,
        windows_launch_syntax(&[crate::windows_shell::WindowsShell::Pwsh]),
        ExecutableNames::WINDOWS,
        None,
        false,
    )
}

pub fn scan_with_project_root(
    command: &str,
    project_root: &Path,
    cwd: &Path,
) -> Vec<PermissionAsk> {
    if !crate::agent_child_env::bash_launch_locale_is_safe(None) {
        return vec![parse_failed_ask(true)];
    }
    scan_with_read_exemption(
        command,
        project_root,
        cwd,
        None,
        super::executable_case::FOLD_EXECUTABLE_CASE,
    )
}

/// Scan before obtaining approval for a local sandboxed command. On Windows,
/// read it in the grammar of the Windows sandbox's selected shell.
pub fn scan_with_project_root_for_sandbox(
    command: &str,
    project_root: &Path,
    cwd: &Path,
) -> Vec<PermissionAsk> {
    with_launch_shell(true, |syntax| {
        if matches!(syntax, Some(LaunchSyntax::Posix(_)))
            && !crate::agent_child_env::bash_launch_locale_is_safe(None)
        {
            return vec![parse_failed_ask(true)];
        }
        scan_in_launch_shell(
            command,
            project_root,
            cwd,
            None,
            syntax,
            ExecutableNames::HOST,
            None,
            inherited_cdpath(None),
        )
    })
}

pub(super) fn default_shell_syntax() -> ShellSyntax {
    crate::bash_background::resolve_shell_path(false, crate::bash_background::BashShell::Bash)
        .as_deref()
        .map_or(ShellSyntax::Posix, shell_syntax)
}

fn scan_with_read_exemption(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    fold_executable_case: bool,
) -> Vec<PermissionAsk> {
    scan_with_syntax_and_names(
        command,
        project_root,
        cwd,
        read_exemption,
        default_shell_syntax(),
        ExecutableNames::with_case_folding(fold_executable_case),
        None,
    )
}

pub(super) fn shell_syntax(path: &Path) -> ShellSyntax {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or(ShellSyntax::Posix, ShellSyntax::for_shell_name)
}

#[cfg(test)]
pub(super) fn scan_with_syntax(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    syntax: ShellSyntax,
) -> Vec<PermissionAsk> {
    scan_with_syntax_and_names(
        command,
        project_root,
        cwd,
        read_exemption,
        syntax,
        ExecutableNames::HOST,
        None,
    )
}

/// [`scan_with_syntax_and_names`] with the host's program lookup rules,
/// letter-case folding turned on or off.
#[cfg(test)]
pub(super) fn scan_with_syntax_and_case(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    syntax: ShellSyntax,
    fold_executable_case: bool,
    launch_names: Option<&HashSet<String>>,
) -> Vec<PermissionAsk> {
    scan_with_syntax_and_names(
        command,
        project_root,
        cwd,
        read_exemption,
        syntax,
        ExecutableNames::with_case_folding(fold_executable_case),
        launch_names,
    )
}

pub(super) fn scan_with_syntax_and_names(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    syntax: ShellSyntax,
    names: ExecutableNames,
    launch_names: Option<&HashSet<String>>,
) -> Vec<PermissionAsk> {
    scan_with_cdpath(
        command,
        project_root,
        cwd,
        read_exemption,
        syntax,
        names,
        launch_names,
        inherited_cdpath(launch_names),
    )
}

/// Whether the launched shell may inherit a `CDPATH` from this process or
/// from the names it is known to get.
pub(super) fn inherited_cdpath(launch_names: Option<&HashSet<String>>) -> bool {
    std::env::var_os("CDPATH").is_some_and(|value| !value.is_empty())
        || launch_names.is_some_and(|names| names.contains("CDPATH"))
}

/// [`scan_with_syntax_and_names`], where `cdpath` tells whether the shell
/// may search `CDPATH` for a relative `cd` operand.
#[allow(clippy::too_many_arguments)]
fn scan_with_cdpath(
    command: &str,
    project_root: &Path,
    cwd: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    syntax: ShellSyntax,
    names: ExecutableNames,
    launch_names: Option<&HashSet<String>>,
    cdpath: bool,
) -> Vec<PermissionAsk> {
    let project_root = resolve_existing(project_root);
    let cwd = resolve_existing(cwd);
    let scan = |command: &str| {
        // Listing the folders that the line's patterns match has one budget for
        // the whole scan (see `glob_matches`).
        super::glob_matches::with_scan_budget(|| {
            super::created_links::scan_line(
                || {
                    scan_at_depth(
                        command,
                        Some(&project_root),
                        Some(cwd.clone()),
                        read_exemption,
                        0,
                        false,
                        false,
                        false,
                        syntax,
                        syntax,
                        names,
                        launch_names,
                        cdpath,
                        unreadable_paths::KnownVars::ALL,
                    )
                },
                || vec![parse_failed_ask(true)],
                |mut asks, earlier| {
                    let mut seen = HashSet::new();
                    for ask in std::mem::take(&mut asks).into_iter().chain(earlier) {
                        push_ask(&mut asks, &mut seen, ask);
                    }
                    asks
                },
            )
        })
    };
    #[cfg(unix)]
    let written_out = expanded_line::scan(command, &cwd, syntax, cdpath, &scan);
    #[cfg(not(unix))]
    let written_out = None;
    let asks = written_out.unwrap_or_else(|| scan(command));
    name_directories(command, asks, &project_root, &cwd)
}

/// `path_syntax` is the shell whose builtin names run without a `PATH`
/// lookup. It differs from `syntax` when a launcher such as `env` runs a
/// program file from Bun Shell code: the launcher looks the name up in `PATH`
/// even when Bun Shell has a builtin of that name.
#[allow(clippy::too_many_arguments)]
fn scan_at_depth(
    command: &str,
    local_project: Option<&Path>,
    mut scan_cwd: Option<PathBuf>,
    read_exemption: Option<ReadExemption<'_>>,
    depth: usize,
    input_tail: bool,
    input_paths: bool,
    quoted_argv_time: bool,
    syntax: ShellSyntax,
    path_syntax: ShellSyntax,
    names: ExecutableNames,
    launch_names: Option<&HashSet<String>>,
    cdpath: bool,
    known_vars: unreadable_paths::KnownVars,
) -> Vec<PermissionAsk> {
    if depth > super::indirect::MAX_DEPTH {
        scan_report::note(Reason::TooComplex, None);
        return vec![parse_failed_ask(true)];
    }
    // Code a launcher starts in a per-process folder has no folder the scan
    // can place.
    let process_cwd = scan_cwd
        .as_deref()
        .filter(|_| depth > 0)
        .and_then(ProcessPath::of);
    if process_cwd.is_some() {
        scan_cwd = None;
    }
    // The folder the line starts in, for arguments of a command whose folder
    // the scan loses (see `escape_arguments::Placements`).
    let escape_start = scan_cwd.clone();
    // A line whose only parse problem is literal redirects between a heredoc
    // opener and a pipe is read from a copy with those redirects moved in
    // front of the operator, which bash runs the same way (see
    // `super::heredoc::opener`). Words, redirect targets and readability come
    // from `source`; command patterns keep the text as written, because the
    // owning statement spans the same bytes in both.
    let Some((tree, repaired)) = permission_tree(command) else {
        return vec![parse_failed_ask(true)];
    };
    let source = repaired.as_deref().unwrap_or(command);

    let root = tree.root_node();
    let Some((command_nodes, heredoc_args)) = super::heredoc_args::permission_commands(root) else {
        return vec![parse_failed_ask(true)];
    };
    if !super::readability::trusted_boundaries(root, source, syntax) {
        return vec![parse_failed_ask(true)];
    }
    scan_report::parts(depth, root, command, source);
    let recover_permission_ask = || {
        let mut ask = parse_failed_ask(true);
        if let Some(project_root) = local_project {
            let (targets, folders) = unreadable_paths::Recovery {
                project_root,
                read_exemption,
                names,
                start: escape_start.as_deref(),
            }
            .known_targets(
                root,
                source,
                &command_nodes,
                &heredoc_args,
                syntax,
                input_tail,
                depth,
                known_vars,
            );
            ask.targets = targets;
            ask.directories = folders;
        }
        ask
    };
    let Some(readable) = super::readability::check(
        root,
        source,
        input_tail,
        syntax,
        names,
        launch_names,
        local_project.is_some(),
    ) else {
        if escape_arguments::active() {
            let placements = escape_arguments::Placements::new(
                root,
                source,
                &command_nodes,
                escape_start.as_deref(),
                cdpath,
            );
            escape_arguments::recover_unreadable_arguments(
                &placements,
                root,
                source,
                &command_nodes,
                &heredoc_args,
            );
            placements.collect_values(root, source);
        }
        return vec![recover_permission_ask()];
    };
    let argv_permission_ask = readable.argv_needs_permission.then(recover_permission_ask);
    let escape_placements = escape_arguments::active().then(|| {
        escape_arguments::Placements::new(
            root,
            source,
            &command_nodes,
            escape_start.as_deref(),
            cdpath,
        )
    });
    if let Some(placements) = &escape_placements {
        placements.collect_values(root, source);
    }
    // Input redirects of a line that writes through `/dev/stdin` and its kin
    // may be written (see `descriptor_aliases`).
    let runs_code = command_nodes.iter().any(|node| {
        !readable.delegated(*node).is_empty()
            || !readable.code_files(*node).is_empty()
            || runs_unseen_code(&readable, source, *node)
    });
    let _aliases = super::descriptor_aliases::enter(root, source, runs_code);
    let mut asks = Vec::new();
    let mut seen = HashSet::new();
    // Unknown parts require exact approval; they must not hide targets that
    // outside-project policy or a command deny rule can still check.
    let mut unreadable = false;
    let mut unreadable_targets = Vec::new();
    let mut script_folders = Some(Directories::default());
    let nested_vars = std::cell::OnceCell::new();
    let mut copy_budget_exhausted = false;
    // An outside working folder is a read only when every command in the
    // line just reads; see `working_directory::operation`.
    let cwd_operation = super::working_directory::operation(
        root,
        source,
        command_nodes.iter().map(|&node| {
            let extra = heredoc_args.get(&node).map_or(&[][..], Vec::as_slice);
            (node, readable.head(node), extra)
        }),
        names,
    );
    if let (Some(project_root), Some(cwd)) = (local_project, scan_cwd.as_deref()) {
        // The starting folder is never an exempt read of a task artifact.
        push_external_path(&mut asks, &mut seen, project_root, cwd, cwd_operation, None);
    }
    if let (Some(_), Some(cwd)) = (local_project, process_cwd) {
        cwd.push(&mut asks, &mut seen, cwd_operation, GrantKind::Subtree);
    }

    // A signal trap's handler may `cd` between any two commands, so no
    // relative path in the line has a known base. Any path that needs one
    // makes the line unreadable below.
    let signal_trap = readable.signal_trap();
    if signal_trap {
        scan_cwd = None;
    }
    let mut builtins = Vec::new();
    collect_rule_builtins(root, &mut builtins);
    // Code-file checks need the cwd of every reachable path, not the last
    // textual cd: that cd may fail, or belong to a different shell or branch.
    let mut code_cwds = HashMap::<_, Option<PathBuf>>::new();
    if let Some(cwd) = scan_cwd.as_deref().filter(|_| readable.needs_code_cwd()) {
        walk_shell_commands_with_effects(
            source,
            cwd,
            &[],
            &Path::is_dir,
            // With CDPATH, bash may find a relative `cd` operand in one of
            // its folders, so the directory after it is unknown.
            &|node| {
                readable.unknown_cwd_effect(node)
                    || (cdpath
                        && matches!(readable.head(node), Some("cd" | "pushd" | "command"))
                        && path_args(&command_parts(source, node))
                            .any(|arg| searches_cdpath(&unquote(arg))))
            },
            &|_| false,
            &mut |node, cwd, _| {
                code_cwds
                    .entry(node.byte_range())
                    .and_modify(|previous| {
                        if previous.as_deref() != cwd {
                            *previous = None;
                        }
                    })
                    .or_insert_with(|| cwd.map(Path::to_owned));
            },
        );
    }

    for (path, at) in readable.write_dirs() {
        let path = Path::new(path);
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else {
            let cwd = match at {
                Some(at) => code_cwds.get(at).and_then(|cwd| cwd.as_deref()),
                None => scan_cwd.as_deref(),
            };
            let Some(cwd) = cwd else {
                unreadable = true;
                continue;
            };
            cwd.join(path)
        };
        let Some(resolved) = super::path_resolution::resolve(&absolute, false) else {
            unreadable = true;
            continue;
        };
        if let Some(project_root) = local_project {
            push_external_path(
                &mut asks,
                &mut seen,
                project_root,
                &resolved,
                AccessOperation::Write,
                None,
            );
        }
    }

    // Fail-closed: tree-sitter parsed successfully but found NO `command`
    // nodes, yet the input has visible content. This happens for shapes
    // that have side effects without invoking a command word, e.g.:
    //   - pure redirects:  `> /tmp/x` (truncate file)
    //   - variable-only:   `FOO=bar`  (set shell variable)
    //   - empty subshell:  `()`
    // Without this fall-back the `bash.rs` guard
    // `if !permission_asks.is_empty()` skips the permission check
    // entirely and the user's `bash: { "*": deny }` rule is bypassed.
    //
    // Pure `cd` does not trigger this branch because tree-sitter still
    // produces a `command` node for it.
    if command_nodes.is_empty() && builtins.is_empty() && !command.trim().is_empty() {
        // Bash still opens the line's redirects (`> w`, `(( 1 )) > w`), so
        // their targets are checked like any command's. A target the scan
        // can't place makes the line unreadable, but one through a
        // per-process folder has its own ask and needs the exact command.
        let mut exact = false;
        if let Some(project_root) = local_project {
            for (statement, _) in super::redirect_args::compound_statements(root) {
                collect_statement_redirects(source, statement, scan_cwd.as_deref(), |target| {
                    let process = matches!(target, RedirectTarget::Process { .. });
                    push_redirect_target(
                        &mut asks,
                        &mut seen,
                        project_root,
                        read_exemption,
                        if process { &mut exact } else { &mut unreadable },
                        target,
                    )
                });
            }
        }
        if exact {
            asks.push(exact_command_ask(command, input_tail, quoted_argv_time));
        }
        let mut ask = parse_failed_ask(unreadable);
        ask.directories = unreadable.then(Directories::default);
        asks.push(ask);
        return asks;
    }

    // Unknown directory changes must not resolve later paths against a stale base.
    let initially_known_cwd = scan_cwd.is_some();
    // A function's body and redirects run in the directory it is called
    // from. That is the starting one when nothing in the line can change
    // directory; otherwise the scan can't tell.
    let call_cwd = scan_cwd.clone().filter(|_| !readable.changes_cwd());
    let functions = super::function_scope::names(root, source);
    // Whether a command can change the directory of the shell that runs it:
    // a directory builtin, `command` (which can run one), a call of one of
    // the line's functions when anything in the line can change directory,
    // or code the scan doesn't read in this shell.
    let changes_dir = |node: Node<'_>| match readable.head(node) {
        Some(head) if functions.contains(head) => readable.changes_cwd(),
        Some(head) if CWD_COMMANDS.contains(&head) || head == "command" => true,
        _ => runs_unseen_code(&readable, source, node),
    };
    let mut scopes = super::tracked_cwd::Scopes::new(root, &changes_dir);
    // Where each command may look its program up: a line that changes
    // `PATH` can make a bare name run a file it or the project holds.
    let path_changes = super::path_lookup::PathChanges::new(root, source, |command| {
        readable.head(command).is_some_and(|head| {
            functions.contains(head) || super::path_lookup::special_builtin(head)
        })
    });
    // Whether the program `decoded` that `node` runs is the one its name
    // says: written without a `/` and looked up in the line's starting
    // `PATH`. A path such as `./cat`, or a bare name after `PATH=.`, may
    // run any file.
    let known_program = |node: Node<'_>, decoded: &str| {
        !decoded.contains(['/', '\\'])
            && (super::path_lookup::skips_path_lookup(decoded, path_syntax)
                || !path_changes.lookup(node).changed())
    };
    let may_change_names = |node: Node<'_>, program: &str| {
        let extra = heredoc_args.get(&node).map_or(&[][..], Vec::as_slice);
        super::working_directory::reads_command(node, source, extra, program).map_or_else(
            || super::line_order::may_change_names(program),
            |reads| !reads,
        )
    };
    // Which commands may run before which: a command that removes, renames
    // or creates names changes where a later `cd` through `..` or `ln` goes.
    let all_commands = command_nodes.clone();
    let mut line_order = super::line_order::LineOrder::new(
        root,
        command_nodes.iter().map(|&node| {
            let changes = match readable.head(node) {
                None => true,
                Some(head) => {
                    let program = program_name(basename(head), names);
                    functions.contains(head)
                        || !known_program(node, head)
                        || may_change_names(node, program.as_ref())
                        || runs_unseen_code(&readable, source, node)
                        || !readable.delegated(node).is_empty()
                        || !readable.code_files(node).is_empty()
                }
            };
            (node, changes)
        }),
        depth > 0,
    );
    // The directories the shell may be in at each command, with the
    // directories pushed by `pushd` earlier in this command line. The bash
    // tool starts a new shell for the line, so its stack starts empty; code
    // this scan delegates to may share a stack the scan can't see.
    let mut tracked = super::tracked_cwd::TrackedCwd::new(scan_cwd.clone(), depth == 0);
    // `exit` ends the shell unless the line defines a function of that name
    // or, before it, runs code the scan doesn't read, which could.
    let unseen_code = command_nodes
        .iter()
        .filter(|node| runs_unseen_code(&readable, source, **node))
        .map(|node| node.start_byte())
        .min();
    let exits = |node: Node<'_>| {
        readable.head(node) == Some("exit")
            && !functions.contains("exit")
            && unseen_code.is_none_or(|at| at > node.start_byte())
    };
    let mut unknown_cwd = false;
    let mut copy_budget = super::copied_links::Budget::new();
    // Bash opens a compound command's redirects just before the command
    // runs, so check each one in the directory of that moment: before the
    // first simple command at or after the start of what it redirects.
    let mut compound = super::redirect_args::compound_statements(root)
        .into_iter()
        .peekable();
    let open_compound = |statement: Node<'_>,
                         scan_cwd: Option<&Path>,
                         asks: &mut Vec<PermissionAsk>,
                         seen: &mut HashSet<String>,
                         unknown_cwd: &mut bool| {
        let Some(project_root) = local_project else {
            return;
        };
        collect_statement_redirects(source, statement, scan_cwd, |target| {
            push_redirect_target(
                asks,
                seen,
                project_root,
                read_exemption,
                unknown_cwd,
                target,
            )
        });
    };
    // What the command before may have changed, noted once the scan has
    // read it (and before the next command is checked).
    let mut changed_by_previous = Vec::new();
    let mut rights_changed = false;
    // Links made while bash expands a command's words apply from that
    // command on (see `created_links::Order::From`), so tell the links
    // which command's paths are being checked. Nested code runs as part of
    // the command that delegates it, and keeps that command's place.
    let place = |position: Option<usize>| {
        if depth == 0 {
            super::created_links::at(position);
        }
    };
    for node in command_nodes {
        line_order.record(std::mem::take(&mut changed_by_previous));
        while let Some((statement, subject)) =
            compound.next_if(|(_, subject)| subject.start_byte() <= node.start_byte())
        {
            scopes.enter(subject, call_cwd.as_deref(), &mut tracked);
            place(Some(statement.start_byte()));
            for cwd in tracked.bases() {
                open_compound(statement, cwd, &mut asks, &mut seen, &mut unknown_cwd);
            }
        }
        scopes.enter(node, call_cwd.as_deref(), &mut tracked);
        place(Some(node.start_byte()));
        let bracket = readable.head(node) == Some("[");
        // Readability already refused unclear boundaries after a redirect
        // target; check again so argv can't silently lose a word.
        if super::redirect_args::arguments(node, source).is_none() {
            return vec![parse_failed_ask(true)];
        }
        let mut parts = command_parts(source, node);
        let recovered = heredoc_args.get(&node);
        if let Some(args) = recovered {
            parts.extend(args.iter().map(|arg| Part {
                text: node_text(source, *arg).to_owned(),
            }));
        }
        // The modeled input word is needed to validate a launcher's arity,
        // but the user only wrote the command prefix that precedes it.
        let omitted = if input_tail
            && node.end_byte() == command.len()
            && parts
                .last()
                .is_some_and(|part| super::indirect::is_input_word(&part.text))
        {
            parts.pop()
        } else {
            None
        };
        if parts.is_empty() {
            continue;
        }

        let Some(decoded) = readable.head(node) else {
            if let Some(placements) = &escape_placements {
                let words: Vec<_> = parts
                    .iter()
                    .skip(1)
                    .map(|part| part.text.as_str())
                    .collect();
                escape_arguments::collect_in_bases(
                    &tracked.bases(),
                    placements,
                    node,
                    &words,
                    |cwd| escape_arguments::collect(words.iter().copied(), cwd),
                );
            }
            unreadable = true;
            tracked.forget();
            continue;
        };
        let code_cwd = code_cwds
            .get(&node.byte_range())
            .and_then(|cwd| cwd.as_deref());
        let unreadable_code_file = readable
            .code_files(node)
            .iter()
            .any(|file| !file.is_ordinary(code_cwd, local_project));
        unreadable |= unreadable_code_file;
        let program = program_name(decoded, names);
        let head = basename(program.as_ref());
        parts[0].text = head.to_owned();
        // The words as typed, so permission patterns keep the command's own
        // spelling.
        let typed: Vec<String> = parts.iter().map(|part| part.text.clone()).collect();
        #[cfg(unix)]
        if depth == 0
            && capturing_omitted_targets()
            && home_words::is_copy_program(head)
            && home_words::line_keeps_home(root, source)
        {
            for part in &mut parts[1..] {
                if let Some(path) = home_words::spelled_out(&part.text) {
                    part.text = path;
                }
            }
        }
        let tokens: Vec<String> = parts.iter().map(|part| part.text.clone()).collect();

        // A function the line defines takes precedence over the `cd`,
        // `pushd` and `popd` builtins in bash, so a command with one of the
        // line's function names is a call of that function, whatever its
        // name. Decide that before following any directory change.
        let function_call = functions.contains(decoded);
        let cwd_builtin = CWD_COMMANDS.contains(&decoded) && !function_call;
        let known = known_program(node, decoded);
        // Whether the target paths still refer to the same places on disk
        // when this command runs.
        let settled = |targets: &[&Path]| line_order.settled(node, targets);
        if let Some(placements) = escape_placements.as_ref().filter(|_| !cwd_builtin) {
            let modeled_head = (known && !function_call && !unreadable_code_file).then_some(head);
            let words: Vec<_> = tokens[1..].iter().map(String::as_str).collect();
            escape_arguments::collect_in_bases(&tracked.bases(), placements, node, &words, |cwd| {
                escape_arguments::collect_command(modeled_head, &words, cwd, &settled)
            });
        }
        #[cfg(unix)]
        if !cwd_builtin && list_arguments::active() {
            for cwd in tracked.bases() {
                list_arguments::collect(program.as_ref(), &tokens[1..], cwd);
            }
        }
        if function_call
            || !known
            || may_change_names(node, head)
            || runs_unseen_code(&readable, source, node)
            || !readable.delegated(node).is_empty()
            || !readable.code_files(node).is_empty()
        {
            // A program the name doesn't tell may change any name.
            let named = if known { head } else { "" };
            changed_by_previous = changed_names(named, &parts, &tracked.bases());
            rights_changed |= cd_fallback::changes_rights(head, &parts);
        }
        if cwd_builtin {
            if let Some(project_root) = local_project {
                for cwd in tracked.bases() {
                    collect_redirection_targets(source, node, cwd, |target| {
                        push_redirect_target(
                            &mut asks,
                            &mut seen,
                            project_root,
                            read_exemption,
                            &mut unknown_cwd,
                            target,
                        )
                    });
                }
                let home = std::env::var_os("HOME").map(PathBuf::from);
                if !signal_trap {
                    let outcome = super::tracked_cwd::outcome(node, &exits);
                    // The same scalar-word check used by `cd` lets the
                    // tracker keep a resolved tilde or quoted HOME/PWD path.
                    let computed_stack = escape_placements.is_some()
                        && head == "pushd"
                        && cd_words(&parts).is_none();
                    tracked.change(outcome, |cwd, stack| {
                        let entry = cd_fallback::Entry {
                            parts: &parts,
                            before: cwd.clone(),
                            cdpath,
                            rights_changed,
                            project_root,
                            operation: cwd_operation,
                        };
                        track_cwd_change(
                            head,
                            &parts,
                            home.as_deref(),
                            cdpath,
                            &settled,
                            cwd,
                            stack,
                        );
                        entry.ask(cwd, &mut asks, &mut seen, &mut unknown_cwd);
                        if computed_stack {
                            stack.forget();
                            *cwd = None;
                        }
                    });
                }
            }
            // A plain directory builtin needs no Bash command ask. Its
            // folder is checked above; redirects that write also need the
            // command ask so Bash rules can match them.
            if !redirect_writes(source, node) {
                continue;
            }
        } else {
            unknown_cwd |= initially_known_cwd && tracked.is_unknown();
        }
        // macOS and Windows match names with Unicode case folding, so a
        // non-ASCII name such as `ſh` can run `sh`. Which program it runs
        // can't be told from the spelling, so the line is unreadable. The
        // command's redirects and the line's other commands keep their own
        // asks, so folder and deny rules still match them.
        let non_ascii_head = names.fold_case && !basename(decoded).is_ascii();
        unreadable |= non_ascii_head;
        if let Some(project_root) = local_project.filter(|_| !cwd_builtin) {
            // The words a launcher such as `xargs` adds from its input are
            // paths the scan can't see; a command that writes them asks for
            // the exact command (see `indirect::Script::input_paths`).
            let path_parts: Vec<Part> = parts
                .iter()
                .cloned()
                .chain(omitted.clone().filter(|_| input_paths))
                .collect();
            let parts = &path_parts;
            let words: Vec<&str> = parts[1..].iter().map(|part| part.text.as_str()).collect();
            // `find … -exec cp -t notes {} +`: without the words that `find`
            // adds, the command seems to copy nothing.
            unreadable |=
                omitted.is_some() && capturing_omitted_targets() && matches!(head, "cp" | "rsync");
            // A program the command runs from a file (`bash x.sh`,
            // `make -f f`) is read from it, as `source` reads its file.
            for file in readable.code_files(node) {
                if let Some(path) = file.location(code_cwd, local_project) {
                    push_external_path(
                        &mut asks,
                        &mut seen,
                        project_root,
                        &path,
                        AccessOperation::Read,
                        None,
                    );
                    continue;
                }
                let (path, cwd) = file.written(code_cwd);
                if let PathArgTarget::Paths(_, process) = literal_path_target(path, cwd) {
                    unknown_cwd |= ProcessPath::push_all(
                        process,
                        &mut asks,
                        &mut seen,
                        AccessOperation::Read,
                        GrantKind::File,
                    );
                }
            }
            if head == "git" && !function_call {
                for cwd in tracked.bases() {
                    let mut process = Vec::new();
                    if super::git_repository::targets(&words, cwd, &mut process, |path| {
                        push_external_path(
                            &mut asks,
                            &mut seen,
                            project_root,
                            path,
                            AccessOperation::Write,
                            None,
                        );
                    }) {
                        unknown_cwd = true;
                        for path in process {
                            path.push(
                                &mut asks,
                                &mut seen,
                                AccessOperation::Write,
                                GrantKind::Subtree,
                            );
                        }
                    }
                }
            }
            // A link maker's folder check: where each link goes, and the
            // files a hard link reads. Words it can't read are checked like
            // any file command's.
            let mut link_maker = false;
            if !function_call && LINK_MAKERS.contains(&head) {
                for cwd in tracked.bases() {
                    match super::created_links::link_paths(head, &words, cwd) {
                        Some((locations, reads)) => {
                            for location in locations {
                                push_external_path(
                                    &mut asks,
                                    &mut seen,
                                    project_root,
                                    &location,
                                    AccessOperation::Write,
                                    None,
                                );
                            }
                            for read in reads {
                                let mut report = |path: &Path| {
                                    push_external_path(
                                        &mut asks,
                                        &mut seen,
                                        project_root,
                                        path,
                                        AccessOperation::Write,
                                        None,
                                    )
                                };
                                match literal_path_target(&read, cwd) {
                                    PathArgTarget::Path(path) => report(&path),
                                    PathArgTarget::Paths(paths, process) => {
                                        paths.iter().for_each(|path| report(path));
                                        unknown_cwd |= ProcessPath::push_all(
                                            process,
                                            &mut asks,
                                            &mut seen,
                                            AccessOperation::Write,
                                            GrantKind::File,
                                        );
                                    }
                                    PathArgTarget::RelativeToUnknown | PathArgTarget::Dynamic => {
                                        unknown_cwd = true
                                    }
                                    PathArgTarget::None => {}
                                }
                            }
                        }
                        None => link_maker = true,
                    }
                }
            }
            if (FILE_COMMANDS.contains(&head) || link_maker) && !unreadable_code_file {
                for cwd in tracked.bases() {
                    for (word, operation, kind) in
                        file_operands(head, &parts, &words, cwd, &settled)
                    {
                        let exemption = if head == "cat" { read_exemption } else { None };
                        let mut report = |path: &Path| {
                            push_scoped_external_path(
                                &mut asks,
                                &mut seen,
                                project_root,
                                path,
                                operation,
                                kind,
                                exemption,
                            );
                        };
                        match word.target(cwd) {
                            PathArgTarget::Path(path) => report(&path),
                            PathArgTarget::Paths(paths, process) => {
                                paths.iter().for_each(|path| report(path));
                                unknown_cwd |= ProcessPath::push_all(
                                    process, &mut asks, &mut seen, operation, kind,
                                );
                            }
                            PathArgTarget::RelativeToUnknown => unknown_cwd = true,
                            // A path the scan can't spell out may be
                            // anywhere: a write there asks for the exact
                            // command, a read asks nothing more.
                            PathArgTarget::Dynamic => {
                                unknown_cwd |= operation == AccessOperation::Write
                            }
                            PathArgTarget::None => {}
                        }
                    }
                }
            }
            // These options and outputs are write targets. The typed file
            // operands above cover different commands; the Git selectors
            // checked by both readers already require write access.
            if !function_call {
                if capturing_omitted_targets() {
                    let extra = recovered.map_or(&[][..], Vec::as_slice);
                    let readers =
                        super::working_directory::recursive_reads(node, source, extra, head);
                    let names_read = pipes_names_on(node, source);
                    for cwd in tracked.bases() {
                        let folders = unpacked_links::targets(head, &words, cwd);
                        unreadable |= folders.is_none();
                        for folder in folders.into_iter().flatten() {
                            push_external_path(
                                &mut asks,
                                &mut seen,
                                project_root,
                                &folder,
                                AccessOperation::Write,
                                None,
                            );
                        }
                        match recursive_operands::collect(
                            head,
                            &words,
                            names_read,
                            &readers,
                            cwd,
                            &settled,
                            &mut copy_budget,
                        ) {
                            Ok(()) => {}
                            Err(super::copied_links::Unknown::Folder) => unknown_cwd = true,
                            Err(super::copied_links::Unknown::Budget) => {
                                copy_budget_exhausted = true
                            }
                            Err(super::copied_links::Unknown::Tree) => unreadable = true,
                        }
                    }
                }
                for folder in super::folder_options::write_folders(head, &words) {
                    if folder == super::folder_options::FolderWord::Unreadable {
                        unreadable = true;
                        continue;
                    }
                    for cwd in tracked.bases() {
                        let mut report = |path: &Path| {
                            push_external_path(
                                &mut asks,
                                &mut seen,
                                project_root,
                                path,
                                AccessOperation::Write,
                                None,
                            );
                        };
                        match super::folder_options::target(&folder, cwd) {
                            PathArgTarget::Path(path) => report(&path),
                            PathArgTarget::Paths(paths, process) => {
                                paths.iter().for_each(|path| report(path));
                                // The options don't tell a file from a folder.
                                unknown_cwd |= ProcessPath::push_all(
                                    process,
                                    &mut asks,
                                    &mut seen,
                                    AccessOperation::Write,
                                    GrantKind::Subtree,
                                );
                            }
                            PathArgTarget::RelativeToUnknown | PathArgTarget::Dynamic => {
                                unknown_cwd = true;
                            }
                            PathArgTarget::None => {}
                        }
                    }
                }
            }

            if !function_call && super::copied_links::is_copy(head) {
                let tar_reader = copy_tar_reader(head, node, source, &readable, names);
                for cwd in tracked.bases() {
                    let mut links = Vec::new();
                    let result = super::copied_links::link_targets(
                        super::copied_links::Command {
                            head,
                            args: &tokens[1..],
                            tar_reader: tar_reader.as_deref(),
                        },
                        cwd,
                        &mut copy_budget,
                        &mut links,
                        unquote,
                        &super::copied_links::Paths {
                            resolve: &copy_path,
                            link_path: &symbolic_link_path,
                        },
                    );
                    for link in links {
                        push_external_path(
                            &mut asks,
                            &mut seen,
                            project_root,
                            &link,
                            AccessOperation::Write,
                            None,
                        );
                    }
                    match result {
                        Ok(()) => {}
                        Err(super::copied_links::Unknown::Folder) => unknown_cwd = true,
                        Err(super::copied_links::Unknown::Budget) => copy_budget_exhausted = true,
                        Err(super::copied_links::Unknown::Tree) => unreadable = true,
                    }
                }
            }
            for cwd in tracked.bases() {
                collect_redirection_targets(source, node, cwd, |target| {
                    push_redirect_target(
                        &mut asks,
                        &mut seen,
                        project_root,
                        read_exemption,
                        &mut unknown_cwd,
                        target,
                    )
                });
            }
        }
        // Links this command makes change where later paths lead. Its own
        // operands are read before it makes any, so note them only now.
        if !function_call && super::link_regions::makes_links(head) {
            let args: Vec<&str> = parts[1..].iter().map(|part| part.text.as_str()).collect();
            // A function the line defines may run its body, written
            // earlier, after this command, and so may a job started with
            // `&` or a pipeline stage written before it; a job or pipeline
            // stage holding this command may run after later code.
            let whole_line = depth > 0
                || !functions.is_empty()
                || super::line_order::runs_again(node)
                || line_order.earlier_may_run_after(node, &all_commands)
                || line_order.later_may_run_before(node, &all_commands);
            // A command that runs while bash expands an enclosing command's
            // words or redirects makes its links before that command uses
            // any of its paths.
            let order = if whole_line {
                super::created_links::Order::WholeLine
            } else if let Some(owner) = super::created_links::expansion_owner(node) {
                super::created_links::Order::From(owner)
            } else {
                super::created_links::Order::After
            };
            for cwd in tracked.bases() {
                super::created_links::record(head, &args, cwd, order, &settled);
            }
        }
        // A call runs the function's body here, after its arguments and
        // redirects are read. When anything in the line can change
        // directory, the body may have done so, which leaves the directory
        // after the call unknown.
        if readable.changes_cwd() && function_call {
            tracked.forget();
        }
        // A sourced file or `eval` may push directories the scan doesn't
        // see, so a later `popd` can't count on an empty stack.
        if runs_unseen_code(&readable, source, node) {
            tracked.forget_stacks();
        }
        // The `command` builtin runs `cd`, `pushd` and `popd` in this shell,
        // never a function of that name, so follow them as if written bare.
        // Only the bare spelling names the builtin; a path such as
        // `/usr/bin/command` runs a program in a child process.
        if let Some(project_root) =
            local_project.filter(|_| decoded == "command" && !function_call && !signal_trap)
        {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let outcome = super::tracked_cwd::outcome(node, &exits);
            tracked.change(outcome, |cwd, stack| {
                let entry = cd_fallback::Entry {
                    parts: &parts,
                    before: cwd.clone(),
                    cdpath,
                    rights_changed,
                    project_root,
                    operation: cwd_operation,
                };
                track_command_cwd_change(&parts, home.as_deref(), cdpath, &settled, cwd, stack);
                entry.ask(cwd, &mut asks, &mut seen, &mut unknown_cwd);
            });
        }
        if (escape_placements.is_some() && matches!(decoded, "source" | "."))
            || (unreadable_code_file
                && (matches!(decoded, "source" | "." | "builtin")
                    || readable.unknown_cwd_effect(node)))
        {
            // Knowing where a sourced file lives says nothing about where it
            // leaves the shell. Its own operands and redirects used the old cwd.
            tracked.forget();
        }

        // Mirror OpenCode's `packages/opencode/src/tool/bash.ts`: only
        // skip `cd`/`pushd`/`popd` (their path checks are handled above). Every other
        // command — including `echo` — must produce a bash ask so the
        // user's permission rules (`bash: { "*": deny, ... }`) actually
        // apply. Previous code excluded `echo` here, which let any
        // command starting with `echo` bypass deny rules.
        if non_ascii_head {
            // The unreadable ask added below stands for this command.
            continue;
        }
        let mut patterns = if recovered.is_some() {
            // The heredoc is not an argument. Use the recovered argv instead.
            let raw_head = if bracket {
                decoded.to_owned()
            } else {
                super::indirect::quote(decoded)
            };
            let head_len = raw_head.len();
            let argv = std::iter::once(raw_head)
                .chain(typed[1..].iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            host_patterns(&argv, Some(0..head_len), names)
        } else {
            command_patterns(command, node, names, quoted_argv_time)
        };
        if let Some(part) = omitted {
            for pattern in &mut patterns {
                if let Some(prefix) = pattern.strip_suffix(&part.text) {
                    *pattern = prefix.trim_end().to_owned();
                }
            }
        }
        let canonical = super::indirect::normalized_words(&typed);
        let first = node
            .child_by_field_name("name")
            .map(|name| node_text(source, name));
        let mut extra = redirect_patterns(
            command,
            node,
            first.unwrap_or(head),
            &typed[1..],
            &patterns,
            names,
            quoted_argv_time,
        );
        if first != Some(head) || depth != 0 || !patterns[0].starts_with(head) || canonical != typed
        {
            let normalized = canonical.join(" ");
            extra.retain(|pattern| *pattern != normalized);
            if !patterns.contains(&normalized) {
                if patterns.len() == 1 {
                    push_bash_ask(&mut asks, &mut seen, vec![normalized], &canonical);
                } else {
                    patterns.insert(1, normalized);
                }
            }
        }
        patterns.extend(extra);
        push_bash_ask(&mut asks, &mut seen, patterns, &canonical);

        // After the line changes `PATH`, a bare name may run a file in any
        // folder it added: ask for the program by each such place inside
        // the project or a folder the user can write, as for `./cat`.
        if let Some(project_root) = local_project.filter(|_| {
            !function_call
                && !decoded.contains(['/', '\\'])
                && !super::path_lookup::skips_path_lookup(decoded, path_syntax)
        }) {
            match path_changes.lookup(node) {
                super::path_lookup::Lookup::Unchanged => {}
                super::path_lookup::Lookup::Unknown => return vec![parse_failed_ask(true)],
                super::path_lookup::Lookup::Folders(folders) => {
                    for (folder, cwd) in folders.iter().flat_map(|folder| {
                        tracked.bases().into_iter().map(move |cwd| (folder, cwd))
                    }) {
                        let written = if folder.is_empty() {
                            "."
                        } else {
                            folder.as_str()
                        };
                        let Some(place) = joined_path(written, cwd)
                            .as_deref()
                            .and_then(resolve_physical)
                        else {
                            return vec![parse_failed_ask(true)];
                        };
                        if !within(&place, project_root) && !super::path_lookup::writable(&place) {
                            continue;
                        }
                        let program = format!("{}/{decoded}", written.trim_end_matches('/'));
                        let raw_head = super::indirect::quote(&program);
                        let head_len = raw_head.len();
                        let candidate = std::iter::once(raw_head)
                            .chain(typed[1..].iter().cloned())
                            .collect::<Vec<_>>();
                        let argv = candidate.join(" ");
                        push_bash_ask(
                            &mut asks,
                            &mut seen,
                            host_patterns(&argv, Some(0..head_len), names),
                            &candidate,
                        );
                    }
                }
            }
        }

        for script in readable.delegated(node) {
            let local_project = local_project.filter(|_| !script.remote);
            // A launcher that moves to a folder (`env -C`, `sudo -D`) runs
            // the code there, so the nested scan starts in it and checks it
            // like any starting folder. One the scan can't place asks for
            // the exact command, even when the code names no path.
            let cwd = match &script.folder {
                None => code_cwd
                    .filter(|_| script.same_directory)
                    .map(Path::to_owned),
                Some(folder) => {
                    let place = match folder {
                        super::indirect::Folder::Literal(text) => {
                            literal_path_target(text, code_cwd)
                        }
                        super::indirect::Folder::Unknown => PathArgTarget::RelativeToUnknown,
                    };
                    unknown_cwd |=
                        local_project.is_some() && !matches!(place, PathArgTarget::Path(_));
                    match place {
                        PathArgTarget::Path(path) => Some(path),
                        // The nested scan asks for a per-process folder, as
                        // it knows whether the code can write there.
                        PathArgTarget::Paths(_, process) => {
                            process.into_iter().next().map(|path| path.path)
                        }
                        _ => None,
                    }
                }
            };
            let nested_syntax = script.syntax.unwrap_or(syntax);
            // A launcher that runs a program file finds it through `PATH`
            // whatever builtins Bun Shell has, so its target gets the Bash
            // and POSIX exemptions. Readability still follows the shell
            // that parses the copy. A delegate that names no shell of its own
            // keeps this scan's PATH rules, so code below a file-running
            // launcher never gets Bun's exemptions back.
            let nested_path_syntax = match script.syntax {
                _ if script.runs_file && nested_syntax == ShellSyntax::Bun => ShellSyntax::Posix,
                None => path_syntax,
                Some(own) => own,
            };
            let nested = super::path_lookup::inheriting(path_changes.launch(node), || {
                scan_at_depth(
                    &script.code,
                    local_project,
                    cwd,
                    read_exemption,
                    depth + 1,
                    script.input_tail,
                    // A script that keeps the input tail (a launcher such as
                    // `env`, `nice` or `timeout` running the command `xargs`
                    // gave it) keeps the paths `xargs` adds to that tail.
                    script.input_paths || (input_paths && script.input_tail),
                    script.quoted_argv_time,
                    nested_syntax,
                    nested_path_syntax,
                    names,
                    // A launcher can change the environment or source startup files.
                    None,
                    cdpath,
                    *nested_vars
                        .get_or_init(|| known_vars.after(&super::heredoc::preorder(root), source)),
                )
            });
            for ask in nested {
                if ask.copy_budget_only {
                    copy_budget_exhausted = true;
                } else if ask.unreadable {
                    unreadable = true;
                    if !script.remote {
                        script_folders = Directories::both(script_folders, ask.directories);
                    }
                    unreadable_targets.extend(ask.targets);
                } else {
                    push_ask(&mut asks, &mut seen, ask);
                }
            }
        }
    }

    for (statement, subject) in compound {
        scopes.enter(subject, call_cwd.as_deref(), &mut tracked);
        place(Some(statement.start_byte()));
        for cwd in tracked.bases() {
            open_compound(statement, cwd, &mut asks, &mut seen, &mut unknown_cwd);
        }
    }
    // A function's redirects open whenever it is called.
    place(None);

    if let Some(project_root) = local_project {
        for redirect in super::redirect_args::function_redirects(root) {
            collect_redirection_targets_from_node(
                source,
                redirect,
                call_cwd.as_deref(),
                &mut |target| {
                    push_redirect_target(
                        &mut asks,
                        &mut seen,
                        project_root,
                        read_exemption,
                        &mut unknown_cwd,
                        target,
                    )
                },
            );
        }
    }

    for (node, head) in builtins {
        let mut patterns =
            command_patterns(command, node, ExecutableNames::EXACT, quoted_argv_time);
        let suffix = compound_suffix(command, node);
        if !suffix.is_empty() {
            let enclosed = format!("{} {suffix}", patterns[0]);
            patterns.push(enclosed);
        }
        push_bash_ask(&mut asks, &mut seen, patterns, &[head.to_owned()]);
    }

    if signal_trap && (unknown_cwd || asks.iter().any(|ask| ask.reason.is_some())) {
        unreadable = true;
    } else if unknown_cwd {
        // A relative folder approval has no stable identity after a dynamic cd.
        // Add exact-command approval without replacing the individual command
        // resources that the host checks against its allow and deny rules.
        asks.push(exact_command_ask(command, input_tail, quoted_argv_time));
    }
    if let Some(ask) = argv_permission_ask {
        return vec![ask];
    }
    if unreadable || copy_budget_exhausted {
        let mut ask = parse_failed_ask(true);
        ask.copy_budget_only = !unreadable;
        ask.targets = unreadable_targets;
        ask.directories = script_folders;
        asks.push(ask);
    }
    asks
}

/// The ask for exactly `command`, with nothing to allow always.
fn exact_command_ask(command: &str, input_tail: bool, quoted_argv_time: bool) -> PermissionAsk {
    scan_report::note(Reason::Dynamic, None);
    // Even an exact approval must omit the word added for launcher analysis.
    let visible_command = if input_tail {
        super::indirect::without_input_word(command)
    } else {
        command
    };
    PermissionAsk {
        kind: PermissionKind::Bash,
        patterns: vec![without_argv_time_quotes(visible_command, quoted_argv_time)
            .unwrap_or_else(|| visible_command.to_owned())],
        always: Vec::new(),
        reason: Some(UNKNOWN_CWD_PERMISSION_REASON.into()),
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: Vec::new(),
    }
}

/// The fail-closed ask: one bash ask for `*`. `unreadable` marks a command
/// the scanner could not parse; a parsed command with no command word (a
/// bare redirect or assignment) gets the same ask without the mark.
pub(super) fn parse_failed_ask(unreadable: bool) -> PermissionAsk {
    PermissionAsk {
        kind: PermissionKind::Bash,
        patterns: vec!["*".to_string()],
        always: Vec::new(),
        reason: None,
        unreadable,
        directories: None,
        copy_budget_only: false,
        targets: Vec::new(),
    }
}

fn permission_tree(command: &str) -> Option<(Tree, Option<String>)> {
    if let Some(tree) = parse_tree(command) {
        Some((tree, None))
    } else {
        scan_report::parsed(super::heredoc::opener::repair(command))
            .map(|(tree, repaired)| (tree, Some(repaired)))
    }
}

/// The permission scanner and worker load guard share the same bash grammar
/// and checked token boundaries, but choose their own failure policy. See
/// [`super::heredoc`] for the additional checks on the grammar's parse.
/// A tree may come from a same-length copy of `command`, so read node text
/// from `command`, never from the tree. That lets the scanner read `[` as a
/// command name and bare `==` or `=~` at the end of a command as an argument.
pub(super) fn parse_tree(command: &str) -> Option<Tree> {
    super::bracket_command::parse_checked(command)
}

/// [`parse_tree`] for best-effort guards: runon directory and write checks,
/// and detection of explicit CPU load. When the checked parse refuses input,
/// these guards still inspect the grammar's parse instead of skipping the
/// command. Never use it for permission decisions.
pub(super) fn parse_tree_best_effort(command: &str) -> Option<Tree> {
    parse_tree(command).or_else(|| super::heredoc::parse_unchecked(command))
}

pub(super) fn collect_commands<'tree>(node: Node<'tree>, out: &mut Vec<Node<'tree>>) {
    if node.kind() == "command" {
        out.push(node);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_commands(child, out);
    }
}

fn collect_rule_builtins<'tree>(node: Node<'tree>, out: &mut Vec<(Node<'tree>, &'static str)>) {
    if matches!(
        node.kind(),
        "declaration_command" | "unset_command" | "test_command"
    ) {
        if let Some(head) = node.child(0) {
            out.push((node, head.kind()));
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_rule_builtins(child, out);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DirectoryTarget {
    pub path: PathBuf,
    /// An uncertain shell mode requires both candidate destinations to be invalid.
    pub alternate_path: Option<PathBuf>,
    pub literal_absolute: bool,
}

/// This runon check is best-effort: callers refuse only changes known to be
/// invalid. Shell behavior the check cannot follow continues to run as before.
/// Follow reachable outer-shell folder and physical-mode alternatives, keeping
/// successful and failed commands separate so `&&` and `||` stay correlated.
/// Treat a valid `cd` to a directory in the checkout snapshot as successful until a command
/// could modify the copied directories or affect how `cd` resolves paths. Keep
/// tracking cwd even when the `known_directory` probe can no longer prove success.
/// Before a command after `;` or a newline, use an unknown cwd if a speculative
/// `cd` failure would leave a different folder than success. Directory changes
/// inside child shells never replace the outer shell's folder.
#[cfg(any(unix, test))]
pub(crate) fn top_level_directory_targets(
    command: &str,
    cwd: &Path,
    known_directory: &dyn Fn(&Path) -> bool,
) -> Vec<DirectoryTarget> {
    walk_shell_commands(command, cwd, &[], known_directory, &mut |_, _, _| {})
}

/// Share the runon directory-flow model with checks of individual commands.
/// An ambiguous working directory is reported as unknown, not guessed.
/// `on_command` gets each simple command, and each compound command (a
/// group, subshell, loop, `if`, `case`, `[[ ]]` or declaration), with the
/// directory it starts in. When that directory is unknown, it also gets the
/// folders the command most likely starts in, which may be empty. A `cd` the
/// walk can't resolve, such as `cd "$X"` or `cd -`, may stay where it was or
/// go anywhere, so its guesses are the folder it started in, the line's
/// starting folder `cwd` and each folder in `fallbacks`. A `cd` into the
/// temporary folder (`$TMPDIR`) leaves no guess.
#[cfg(any(unix, test))]
pub(super) fn walk_shell_commands(
    command: &str,
    cwd: &Path,
    fallbacks: &[PathBuf],
    known_directory: &dyn Fn(&Path) -> bool,
    on_command: &mut dyn FnMut(Node<'_>, Option<&Path>, &[PathBuf]),
) -> Vec<DirectoryTarget> {
    walk_shell_commands_with_effects(
        command,
        cwd,
        fallbacks,
        known_directory,
        &|_| false,
        &|_| false,
        on_command,
    )
}

pub(super) mod write_cwd;

#[cfg(unix)]
pub(super) fn walk_write_commands(
    command: &str,
    cwd: &Path,
    checkout: &Path,
    known_directory: &dyn Fn(&Path) -> bool,
    track_oldpwd: bool,
    on_command: &mut dyn FnMut(Node<'_>, Option<&Path>, &[PathBuf]),
) {
    walk_shell_commands_with_tracking(
        command,
        cwd,
        &[checkout.to_path_buf()],
        known_directory,
        ShellWalk {
            write_checkout: Some(checkout),
            track_oldpwd,
            unknown_cwd_effect: &|_| false,
            discard_guesses: &|_| false,
        },
        on_command,
    );
}

struct ShellWalk<'a> {
    write_checkout: Option<&'a Path>,
    track_oldpwd: bool,
    unknown_cwd_effect: &'a dyn Fn(Node<'_>) -> bool,
    discard_guesses: &'a dyn Fn(Node<'_>) -> bool,
}

fn walk_shell_commands_with_effects(
    command: &str,
    cwd: &Path,
    fallbacks: &[PathBuf],
    known_directory: &dyn Fn(&Path) -> bool,
    unknown_cwd_effect: &dyn Fn(Node<'_>) -> bool,
    discard_guesses: &dyn Fn(Node<'_>) -> bool,
    on_command: &mut dyn FnMut(Node<'_>, Option<&Path>, &[PathBuf]),
) -> Vec<DirectoryTarget> {
    walk_shell_commands_with_tracking(
        command,
        cwd,
        fallbacks,
        known_directory,
        ShellWalk {
            write_checkout: None,
            track_oldpwd: false,
            unknown_cwd_effect,
            discard_guesses,
        },
        on_command,
    )
}

fn walk_shell_commands_with_tracking(
    command: &str,
    cwd: &Path,
    fallbacks: &[PathBuf],
    known_directory: &dyn Fn(&Path) -> bool,
    walk: ShellWalk<'_>,
    on_command: &mut dyn FnMut(Node<'_>, Option<&Path>, &[PathBuf]),
) -> Vec<DirectoryTarget> {
    const MAX_CWD_PATHS: usize = 8;

    struct Targets<'a> {
        directories: Vec<DirectoryTarget>,
        on_command: &'a mut dyn FnMut(Node<'_>, Option<&Path>, &[PathBuf]),
        walk: ShellWalk<'a>,
        inherited_home: Option<PathBuf>,
        // Guessed folders for a `cd` the walk can't resolve, besides the one
        // it starts in.
        fallbacks: Vec<PathBuf>,
    }
    impl std::ops::Deref for Targets<'_> {
        type Target = Vec<DirectoryTarget>;
        fn deref(&self) -> &Self::Target {
            &self.directories
        }
    }
    impl std::ops::DerefMut for Targets<'_> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.directories
        }
    }

    #[derive(Clone, Default, PartialEq, Eq)]
    struct ShellOptions {
        physical: Option<bool>,
        inherited_home: bool,
        write_bindings: Option<write_cwd::Bindings>,
    }
    impl ShellOptions {
        fn join(self, other: Self) -> Self {
            Self {
                physical: if self.physical == other.physical {
                    self.physical
                } else {
                    None
                },
                inherited_home: self.inherited_home && other.inherited_home,
                write_bindings: self
                    .write_bindings
                    .zip(other.write_bindings)
                    .map(|(left, right)| left.join(right)),
            }
        }
    }
    #[derive(Clone, PartialEq, Eq)]
    struct ShellState {
        cwd: PathBuf,
        options: ShellOptions,
        snapshot_unchanged: bool,
        // A possible failure after another command, not a missing snapshot folder.
        uncertain_cd_failure: bool,
        // Reached only by a `cd` or `pushd` that may have failed. Guesses
        // prefer other states: a literal `cd` most likely succeeds.
        after_failed_cd: bool,
    }
    impl ShellState {
        fn same_shell(&self, other: &Self) -> bool {
            self.cwd == other.cwd
                && self.options == other.options
                && self.snapshot_unchanged == other.snapshot_unchanged
                && self.uncertain_cd_failure == other.uncertain_cd_failure
        }
    }
    /// Join two lists of guessed folders. When either side has no useful
    /// guess, neither has the join; a list that grows past a few folders is
    /// too vague to check paths against.
    fn merge_guesses(
        left: Option<Vec<PathBuf>>,
        right: Option<Vec<PathBuf>>,
    ) -> Option<Vec<PathBuf>> {
        let mut merged = left?;
        for path in right? {
            if !merged.contains(&path) {
                merged.push(path);
            }
        }
        (merged.len() <= 2 * MAX_CWD_PATHS).then_some(merged)
    }
    /// The folders of `states`, leaving out those only a failed `cd` reaches
    /// unless every state is one.
    fn likely_folders(states: &[ShellState]) -> Vec<PathBuf> {
        let mut likely: Vec<PathBuf> = Vec::new();
        let all_failed = states.iter().all(|state| state.after_failed_cd);
        for state in states {
            if (all_failed || !state.after_failed_cd) && !likely.contains(&state.cwd) {
                likely.push(state.cwd.clone());
            }
        }
        likely
    }
    #[derive(Clone)]
    enum Paths {
        Known(Vec<ShellState>),
        // The folder is unknown, but the shell options may still be known.
        // The guesses are the folders it most likely is, for checks that
        // would rather look at too many folders than skip a relative path;
        // `None` when the walk has no useful guess.
        Unknown(ShellOptions, Option<Vec<PathBuf>>),
    }
    impl Paths {
        fn empty() -> Self {
            Self::Known(Vec::new())
        }
        fn one(cwd: PathBuf, physical: bool, write_bindings: Option<write_cwd::Bindings>) -> Self {
            Self::Known(vec![ShellState {
                cwd,
                options: ShellOptions {
                    physical: Some(physical),
                    inherited_home: true,
                    write_bindings,
                },
                snapshot_unchanged: true,
                uncertain_cd_failure: false,
                after_failed_cd: false,
            }])
        }
        fn is_empty(&self) -> bool {
            matches!(self, Self::Known(paths) if paths.is_empty())
        }
        fn options(&self) -> ShellOptions {
            match self {
                Self::Unknown(options, _) => options.clone(),
                Self::Known(states) => states
                    .iter()
                    .map(|state| state.options.clone())
                    .reduce(ShellOptions::join)
                    .unwrap_or_default(),
            }
        }
        fn insert(&mut self, state: ShellState) {
            match self {
                Self::Unknown(options, guesses) => {
                    *options = options.clone().join(state.options);
                    *guesses = merge_guesses(guesses.take(), Some(vec![state.cwd]));
                }
                Self::Known(paths) => {
                    if let Some(existing) = paths.iter_mut().find(|path| path.same_shell(&state)) {
                        existing.after_failed_cd &= state.after_failed_cd;
                        return;
                    }
                    // Too many possible shell states make the set unknown; never discard
                    // just the extra folder and keep pretending the set is complete.
                    if paths.len() >= MAX_CWD_PATHS {
                        let options = paths.iter().fold(state.options, |options, path| {
                            options.join(path.options.clone())
                        });
                        let guesses = paths.iter().map(|path| path.cwd.clone()).collect();
                        *self = Self::Unknown(
                            options,
                            merge_guesses(Some(guesses), Some(vec![state.cwd])),
                        );
                    } else {
                        paths.push(state);
                    }
                }
            }
        }
        fn union(mut self, other: Self) -> Self {
            if self.is_empty() {
                return other;
            }
            match other {
                Self::Unknown(options, guesses) => Self::Unknown(
                    self.options().join(options),
                    merge_guesses(self.guesses(), guesses),
                ),
                Self::Known(paths) => {
                    for path in paths {
                        self.insert(path);
                    }
                    self
                }
            }
        }
        fn map_options(self, mut update: impl FnMut(&mut ShellOptions)) -> Self {
            match self {
                Self::Unknown(mut options, guesses) => {
                    update(&mut options);
                    Self::Unknown(options, guesses)
                }
                Self::Known(states) => {
                    let mut result = Self::empty();
                    for mut state in states {
                        update(&mut state.options);
                        result.insert(state);
                    }
                    result
                }
            }
        }
        fn forget_home(self) -> Self {
            self.map_options(|options| options.inherited_home = false)
        }
        fn with_physical(self, physical: Option<bool>) -> Self {
            self.map_options(|options| options.physical = physical)
        }
        fn update_bindings(self, mut update: impl FnMut(&mut write_cwd::Bindings)) -> Self {
            self.map_options(|options| {
                if let Some(bindings) = &mut options.write_bindings {
                    update(bindings);
                }
            })
        }
        fn snapshot_unchanged(&self) -> bool {
            match self {
                Self::Known(states) => states.iter().all(|state| state.snapshot_unchanged),
                Self::Unknown(..) => false,
            }
        }
        /// Every folder this may be: the known ones, or the guesses.
        fn guesses(&self) -> Option<Vec<PathBuf>> {
            match self {
                Self::Known(states) => Some(states.iter().map(|state| state.cwd.clone()).collect()),
                Self::Unknown(_, guesses) => guesses.clone(),
            }
        }
        /// The folder a command starts in when every state agrees on it, and
        /// otherwise the folders it most likely starts in.
        fn command_cwd(&self) -> (Option<&Path>, Vec<PathBuf>) {
            match self {
                Self::Known(states) => {
                    if let Some(first) = states
                        .first()
                        .filter(|first| states.iter().all(|state| state.cwd == first.cwd))
                    {
                        return (Some(first.cwd.as_path()), Vec::new());
                    }
                    (None, likely_folders(states))
                }
                Self::Unknown(_, guesses) => (None, guesses.clone().unwrap_or_default()),
            }
        }
        fn invalidate_snapshot(mut self) -> Self {
            if let Self::Known(states) = &mut self {
                for state in states {
                    state.snapshot_unchanged = false;
                }
            }
            self
        }
    }
    struct Flow {
        success: Paths,
        failure: Paths,
    }
    impl Flow {
        fn success(paths: Paths) -> Self {
            Self {
                success: paths,
                failure: Paths::empty(),
            }
        }
        fn failure(paths: Paths) -> Self {
            Self {
                success: Paths::empty(),
                failure: paths,
            }
        }
        fn either(paths: Paths) -> Self {
            Self {
                success: paths.clone(),
                failure: paths,
            }
        }
        fn followed_by(self, condition: Condition, evaluate: impl FnOnce(Paths) -> Self) -> Self {
            match condition {
                Condition::And => {
                    let right = evaluate(self.success);
                    Self {
                        success: right.success,
                        failure: self.failure.union(right.failure),
                    }
                }
                Condition::Or => {
                    let right = evaluate(self.failure);
                    Self {
                        success: self.success.union(right.success),
                        failure: right.failure,
                    }
                }
            }
        }
        fn all(self) -> Paths {
            let mut paths = self.success.union(self.failure);
            let options = paths.options();
            if let Paths::Known(states) = &mut paths {
                let uncertain_failure = states.iter().any(|state| state.uncertain_cd_failure);
                let different_folders = states
                    .first()
                    .is_some_and(|first| states.iter().any(|state| state.cwd != first.cwd));
                if uncertain_failure && different_folders {
                    return Paths::Unknown(options, Some(likely_folders(states)));
                }
                for state in states {
                    state.uncertain_cd_failure = false;
                }
            }
            paths
        }
    }
    #[derive(Clone, Copy)]
    enum Condition {
        And,
        Or,
    }
    enum ChainPart<'tree> {
        Operand { node: Node<'tree>, redirected: bool },
        Pipe,
        Condition(Condition),
    }
    enum SetModeChange {
        Unchanged,
        Set(bool),
        Unknown,
    }

    fn literal_word(raw: &str) -> Option<String> {
        let mut parsed = crate::bash_parse::parse(raw)?;
        (parsed.args.len() == 1 && parsed.appends_to.is_none() && parsed.heredoc.is_none())
            .then(|| parsed.args.remove(0))
    }
    fn followable_pushd(parts: &[Part], bindings: Option<&write_cwd::Bindings>) -> bool {
        let mut args = parts.iter().skip(1);
        let Some(first) = args.next() else {
            return false;
        };
        let options_ended = literal_word(&first.text).as_deref() == Some("--");
        let operand = if options_ended {
            args.next()
        } else {
            Some(first)
        };
        let Some(operand) = operand.filter(|_| args.next().is_none()) else {
            return false;
        };
        let raw = &operand.text;
        let word = if raw == "~" || raw.starts_with("~/") {
            literal_word(&format!("\\{raw}"))
        } else {
            literal_word(raw).or_else(|| bindings?.word(raw))
        };
        word.is_some_and(|word| pushd_directory_word(&word, options_ended))
    }
    /// Return the physical-mode change and whether the arguments are only known options.
    fn set_options(parts: &[Part]) -> (SetModeChange, bool) {
        let mut change = SetModeChange::Unchanged;
        let mut args = parts.iter().skip(1);
        while let Some(part) = args.next() {
            let Some(word) = literal_word(&part.text) else {
                return (SetModeChange::Unknown, false);
            };
            if matches!(word.as_str(), "--" | "-" | "+") {
                return (change, false);
            }
            if !word.starts_with(['-', '+']) {
                return (change, false);
            }
            let enabled = word.starts_with('-');
            let mut flags = word[1..].chars().peekable();
            while let Some(flag) = flags.next() {
                match flag {
                    'P' => change = SetModeChange::Set(enabled),
                    'o' => {
                        if flags.peek().is_some() {
                            return (SetModeChange::Unknown, false);
                        }
                        let Some(option) = args.next() else {
                            return (change, true);
                        };
                        let Some(option) = literal_word(&option.text) else {
                            return (SetModeChange::Unknown, false);
                        };
                        if option == "physical" {
                            change = SetModeChange::Set(enabled);
                        } else if !matches!(
                            option.as_str(),
                            "allexport"
                                | "braceexpand"
                                | "emacs"
                                | "errexit"
                                | "errtrace"
                                | "functrace"
                                | "hashall"
                                | "histexpand"
                                | "history"
                                | "ignoreeof"
                                | "keyword"
                                | "monitor"
                                | "noclobber"
                                | "noexec"
                                | "noglob"
                                | "nolog"
                                | "notify"
                                | "nounset"
                                | "onecmd"
                                | "pipefail"
                                | "posix"
                                | "privileged"
                                | "verbose"
                                | "vi"
                                | "xtrace"
                        ) {
                            return (SetModeChange::Unknown, false);
                        }
                    }
                    flag if "abefhkmnptuvxBCEHT".contains(flag) => {}
                    _ => return (SetModeChange::Unknown, false),
                }
            }
        }
        (change, parts.len() > 1)
    }
    /// The folder `cd` or `pushd` names and the `$PWD` it leaves (`None`
    /// when the scan can't tell). `settled` tells that nothing run before
    /// it in the line can have changed the folders on disk.
    enum CdTarget {
        Folder(DirectoryTarget, Option<PathBuf>),
        RunnerTemp,
    }
    fn resolve_target(
        head: &str,
        parts: &[Part],
        cwd: Option<&Path>,
        inherited_home: Option<&Path>,
        default_physical: bool,
        settled: bool,
        expand: &impl Fn(&str) -> Option<String>,
    ) -> Option<CdTarget> {
        let mut physical = default_physical;
        let mut options = true;
        let mut operand = None;
        for part in parts.iter().skip(1) {
            let word = literal_word(&part.text);
            if options {
                if word.as_deref() == Some("--") {
                    options = false;
                    continue;
                }
                if let Some(flags) = word
                    .as_deref()
                    .filter(|word| word.starts_with('-') && word.len() > 1)
                {
                    if head == "cd" {
                        // Bash processes option letters in order; the last -L/-P wins.
                        for flag in flags.chars().skip(1) {
                            match flag {
                                'L' => physical = false,
                                'P' => physical = true,
                                'e' | '@' => {}
                                _ => return None,
                            }
                        }
                    }
                    continue;
                }
            }
            if operand.replace(part.text.as_str()).is_some() {
                return None;
            }
            options = false;
        }
        let raw = operand?;
        let (joined, literal_absolute) = if raw == "~" || raw.starts_with("~/") {
            // Inspect the caller's intended local path without rewriting the
            // command. Only the unquoted tilde is special; the suffix must
            // still parse as literal shell text.
            let text = literal_word(&format!("\\{raw}"))?;
            let suffix = text[1..].trim_start_matches('/');
            let home = inherited_home?;
            let mut path = home.to_path_buf();
            if !suffix.is_empty() {
                // The slash after `~` belongs to HOME even if the remaining
                // text starts with another slash or a drive prefix.
                path.as_mut_os_string().push("/");
                path.as_mut_os_string().push(suffix);
            }
            (path, false)
        } else {
            let text = literal_word(raw)
                .filter(|text| text != "-")
                .or_else(|| expand(raw))?;
            if text == "-" || (head == "pushd" && text.starts_with('+')) {
                return None;
            }
            if write_cwd::is_runner_temp(&text) {
                return Some(CdTarget::RunnerTemp);
            }
            if text.contains('\0') {
                return None;
            }
            if Path::new(&text).is_absolute() {
                (PathBuf::from(text), true)
            } else {
                (cwd?.join(text), false)
            }
        };
        // Default cd follows logical PWD: fold .. before resolving symlinks
        // for the containment check, and retain that logical spelling to walk.
        let next_cwd = cd_pwd(&joined, physical, |path| {
            Some(crate::system_temp::resolve_with_existing_ancestors(path))
        })?;
        let path = crate::system_temp::resolve_with_existing_ancestors(&next_cwd);
        // Bash falls back to the operand as written, which the kernel
        // follows physically, when the folded folder can't be entered: so
        // where the two differ, the folded one holds only when it exists
        // now and nothing before the change can have removed it.
        let follows_fold = physical
            || path == crate::system_temp::resolve_with_existing_ancestors(&joined)
            || (settled && cd_fallback::can_enter(&next_cwd));
        Some(CdTarget::Folder(
            DirectoryTarget {
                path,
                alternate_path: None,
                literal_absolute,
            },
            follows_fold.then_some(next_cwd),
        ))
    }
    /// Guesses for the folder after a `cd`, `pushd` or `popd` the walk can't
    /// resolve, which started in one of the folders `from`: it may have
    /// stayed there, or gone anywhere, most often to a starting folder. A
    /// change into the temporary folder leaves the checkout, so it leaves no
    /// folder to guess.
    fn unresolved_guesses(
        parts: &[Part],
        from: Option<Vec<PathBuf>>,
        fallbacks: &[PathBuf],
    ) -> Option<Vec<PathBuf>> {
        let enters_temporary_folder = parts.iter().skip(1).any(|part| {
            let text = part.text.strip_prefix('"').unwrap_or(&part.text);
            ["$TMPDIR", "${TMPDIR}"].iter().any(|name| {
                text.strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '"']))
            })
        });
        if enters_temporary_folder {
            return None;
        }
        merge_guesses(from, Some(fallbacks.to_vec()))
    }
    fn directory_change(
        head: &str,
        parts: &[Part],
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> Flow {
        let fallbacks = targets.fallbacks.clone();
        if head == "pushd" && !followable_pushd(parts, incoming.options().write_bindings.as_ref()) {
            // Stack rotation or an unmodeled stack edit cannot establish a
            // successful cwd. Failure still leaves the incoming folder intact.
            return Flow {
                success: Paths::Unknown(
                    incoming.options(),
                    unresolved_guesses(parts, incoming.guesses(), &fallbacks),
                ),
                failure: incoming,
            };
        }
        let mut success = Paths::empty();
        let mut failure = Paths::empty();
        let mut emitted: Vec<DirectoryTarget> = Vec::new();
        let inherited_home = targets
            .inherited_home
            .as_deref()
            .filter(|_| incoming.options().inherited_home);
        let track_oldpwd = targets.walk.track_oldpwd;
        let write_checkout = targets.walk.write_checkout;
        let mut resolve = |cwd: Option<&Path>, mut options: ShellOptions, snapshot_unchanged| {
            let expand = |raw: &str| {
                options
                    .write_bindings
                    .as_ref()?
                    .operand(raw, head == "cd" && track_oldpwd)
            };
            let resolved = match options.physical {
                Some(physical) => resolve_target(
                    head,
                    parts,
                    cwd,
                    inherited_home,
                    physical,
                    snapshot_unchanged,
                    &expand,
                ),
                None => resolve_target(
                    head,
                    parts,
                    cwd,
                    inherited_home,
                    false,
                    snapshot_unchanged,
                    &expand,
                )
                .zip(resolve_target(
                    head,
                    parts,
                    cwd,
                    inherited_home,
                    true,
                    snapshot_unchanged,
                    &expand,
                ))
                .and_then(|(logical, physical)| match (logical, physical) {
                    (CdTarget::RunnerTemp, CdTarget::RunnerTemp) => Some(CdTarget::RunnerTemp),
                    (
                        CdTarget::Folder(mut logical, logical_cwd),
                        CdTarget::Folder(physical, physical_cwd),
                    ) => {
                        if logical.path != physical.path {
                            logical.alternate_path = Some(physical.path);
                        }
                        // A divergent logical/physical walk cannot establish the
                        // next folder, even if one candidate is allowed remotely.
                        let next_cwd = logical_cwd.filter(|cwd| Some(cwd) == physical_cwd.as_ref());
                        Some(CdTarget::Folder(logical, next_cwd))
                    }
                    _ => None,
                }),
            };
            if track_oldpwd && resolved.is_some() {
                if let Some(bindings) = &mut options.write_bindings {
                    bindings.remember_previous(cwd);
                }
            }
            if matches!(resolved, Some(CdTarget::RunnerTemp)) {
                // There is no local path for the runner's temp directory, and
                // the starting checkout is not a useful guess for a scratch cd.
                success = success.clone().union(Paths::Unknown(options, None));
                return true;
            }
            if let Some(CdTarget::Folder(target, next_cwd)) = resolved {
                let literal_temp = |path: &Path| {
                    write_checkout.is_some_and(|checkout| {
                        !path.starts_with(checkout)
                            && (path.starts_with("/tmp") || path.starts_with("/private/tmp"))
                    })
                };
                // A scratch path may be created by an earlier command. An
                // absolute checkout path can also re-anchor an unplaced script.
                let known = |path: &Path| {
                    literal_temp(path)
                        || ((snapshot_unchanged || (track_oldpwd && cwd.is_none_or(literal_temp)))
                            && known_directory(path))
                };
                let known_success = known(&target.path)
                    && target
                        .alternate_path
                        .as_ref()
                        .is_none_or(|path| known(path));
                if let Some(next_cwd) = next_cwd {
                    success.insert(ShellState {
                        cwd: next_cwd,
                        options,
                        snapshot_unchanged,
                        uncertain_cd_failure: false,
                        after_failed_cd: false,
                    });
                } else {
                    let guesses = std::iter::once(target.path.clone())
                        .chain(target.alternate_path.clone())
                        .collect();
                    success = success
                        .clone()
                        .union(Paths::Unknown(options, Some(guesses)));
                }
                if !emitted.contains(&target) {
                    emitted.push(target);
                }
                known_success
            } else {
                let from = cwd.map(|cwd| vec![cwd.to_path_buf()]);
                let guesses = unresolved_guesses(parts, from, &fallbacks);
                success = success.clone().union(Paths::Unknown(options, guesses));
                false
            }
        };
        match &incoming {
            Paths::Known(paths) => {
                for state in paths {
                    if !resolve(
                        Some(state.cwd.as_path()),
                        state.options.clone(),
                        state.snapshot_unchanged,
                    ) {
                        let mut unchanged = state.clone();
                        unchanged.uncertain_cd_failure |= !state.snapshot_unchanged;
                        unchanged.after_failed_cd = true;
                        failure.insert(unchanged);
                    }
                }
            }
            Paths::Unknown(options, guesses) => {
                let known_success = resolve(None, options.clone(), false);
                if !known_success {
                    failure = incoming.clone();
                }
                // A relative destination from an unknown folder is guessed
                // from each guess of that folder. The guesses are never
                // reported as directory targets.
                if let (false, Paths::Unknown(_, success_guesses @ None)) =
                    (known_success, &mut success)
                {
                    *success_guesses = guesses
                        .as_ref()
                        .and_then(|guesses| {
                            guesses
                                .iter()
                                .map(|guess| {
                                    resolve_target(
                                        head,
                                        parts,
                                        Some(guess),
                                        inherited_home,
                                        options.physical.unwrap_or(false),
                                        false,
                                        &|_| None,
                                    )
                                    .and_then(|target| {
                                        match target {
                                            CdTarget::Folder(target, next_cwd) => {
                                                Some(next_cwd.unwrap_or(target.path))
                                            }
                                            CdTarget::RunnerTemp => None,
                                        }
                                    })
                                })
                                .collect::<Option<Vec<_>>>()
                        })
                        .or_else(|| unresolved_guesses(parts, guesses.clone(), &fallbacks));
                }
            }
        }
        targets.extend(emitted);
        // Missing or unresolved destinations may still fail and leave the cwd unchanged.
        Flow { success, failure }
    }
    fn inspect_independent_children(
        node: Node<'_>,
        source: &str,
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let _ = evaluate(child, source, incoming.clone(), targets, known_directory);
        }
    }
    fn inspect_substitutions(
        node: Node<'_>,
        source: &str,
        incoming: &Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> bool {
        if matches!(node.kind(), "command_substitution" | "process_substitution") {
            let _ = evaluate(node, source, incoming.clone(), targets, known_directory);
            return true;
        }
        let mut cursor = node.walk();
        let mut found = false;
        for child in node.named_children(&mut cursor) {
            found |= inspect_substitutions(child, source, incoming, targets, known_directory);
        }
        found
    }
    fn collect_chain<'tree>(node: Node<'tree>, parts: &mut Vec<ChainPart<'tree>>) {
        match node.kind() {
            "list" | "pipeline" => {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    match child.kind() {
                        "|" | "|&" => parts.push(ChainPart::Pipe),
                        "&&" => parts.push(ChainPart::Condition(Condition::And)),
                        "||" => parts.push(ChainPart::Condition(Condition::Or)),
                        "comment" => {}
                        _ if child.is_named() => collect_chain(child, parts),
                        _ => {}
                    }
                }
                return;
            }
            "redirected_statement" => {
                if let Some(body) = node.child_by_field_name("body") {
                    let first = parts.len();
                    collect_chain(body, parts);
                    if let Some(ChainPart::Operand { redirected, .. }) = parts[first..].last_mut() {
                        *redirected = true;
                    }
                    return;
                }
            }
            _ => {}
        }
        parts.push(ChainPart::Operand {
            node,
            redirected: false,
        });
    }
    fn evaluate_chain(
        node: Node<'_>,
        source: &str,
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> Flow {
        // A redirection can make tree-sitter group an AND-OR list as a pipeline
        // stage or redirection body. Recover shell precedence before isolating
        // pipeline stages; explicit shell groups stay opaque to this pass.
        let mut parts = Vec::new();
        collect_chain(node, &mut parts);
        let mut flow = Flow::success(incoming);
        let mut connector = Condition::And;
        for segment in parts.split_inclusive(|part| matches!(part, ChainPart::Condition(_))) {
            let (pipeline, next) = match segment.split_last() {
                Some((ChainPart::Condition(condition), rest)) => (rest, *condition),
                _ => (segment, Condition::And),
            };
            flow = flow.followed_by(connector, |entry| {
                evaluate_pipeline(pipeline, source, entry, targets, known_directory)
            });
            connector = next;
        }
        flow
    }
    fn evaluate_pipeline(
        parts: &[ChainPart<'_>],
        source: &str,
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> Flow {
        let isolated = parts.iter().any(|part| matches!(part, ChainPart::Pipe));
        for part in parts {
            let ChainPart::Operand { node, redirected } = part else {
                continue;
            };
            let entry = if *redirected {
                incoming.clone().invalidate_snapshot()
            } else {
                incoming.clone()
            };
            let inner = evaluate(*node, source, entry.clone(), targets, known_directory);
            if !isolated {
                return if *redirected {
                    // A failed redirection prevents this operand from running.
                    Flow {
                        success: inner.success,
                        failure: inner.failure.union(entry),
                    }
                } else {
                    inner
                };
            }
        }
        Flow::either(incoming.invalidate_snapshot())
    }
    fn keeps_loop_cwd(node: Node<'_>, source: &str) -> bool {
        match node.kind() {
            "command" => command_parts(source, node)
                .first()
                .and_then(|part| literal_word(&part.text))
                .is_some_and(|head| {
                    !matches!(
                        head.as_str(),
                        "cd" | "pushd"
                            | "popd"
                            | "source"
                            | "."
                            | "eval"
                            | "alias"
                            | "set"
                            | "shopt"
                            | "builtin"
                            | "command"
                            | "exec"
                            | "trap"
                    )
                }),
            "do_group" | "list" | "pipeline" => {
                let mut cursor = node.walk();
                let mut children = node.named_children(&mut cursor);
                children.all(|child| keeps_loop_cwd(child, source))
            }
            "redirected_statement" => node
                .child_by_field_name("body")
                .is_none_or(|body| keeps_loop_cwd(body, source)),
            "subshell" | "comment" => true,
            _ => false,
        }
    }
    fn assigns_home(node: Node<'_>, source: &str) -> bool {
        node.kind() == "variable_assignment"
            && node
                .child_by_field_name("name")
                .is_some_and(|name| node_text(source, name) == "HOME")
    }
    fn changes_home(node: Node<'_>, source: &str) -> bool {
        match node.kind() {
            "variable_assignment" => assigns_home(node, source),
            "command" | "declaration_command" | "unset_command" => {
                let mut cursor = node.walk();
                let mut children = node.named_children(&mut cursor);
                if node.kind() == "unset_command" {
                    children.any(|child| {
                        literal_word(node_text(source, child)).as_deref() == Some("HOME")
                    })
                } else {
                    children.any(|child| assigns_home(child, source))
                }
            }
            _ => false,
        }
    }
    fn evaluate(
        node: Node<'_>,
        source: &str,
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> Flow {
        if incoming.is_empty() {
            return Flow::success(incoming);
        }
        if matches!(
            node.kind(),
            "subshell"
                | "compound_statement"
                | "if_statement"
                | "while_statement"
                | "for_statement"
                | "c_style_for_statement"
                | "case_statement"
                | "test_command"
                | "declaration_command"
                | "unset_command"
        ) {
            // Bash opens the redirects written after a compound command once,
            // just before it runs, so report it with the directory it starts in.
            let (cwd, guesses) = incoming.command_cwd();
            (targets.on_command)(node, cwd, &guesses);
        }
        match node.kind() {
            "subshell" | "command_substitution" | "process_substitution" => {
                let _ = evaluate_sequence(node, source, incoming.clone(), targets, known_directory);
                return Flow::either(incoming.invalidate_snapshot());
            }
            "list" | "pipeline" => {
                return evaluate_chain(node, source, incoming, targets, known_directory);
            }
            "for_statement" => {
                if let Some(body) = node
                    .child_by_field_name("body")
                    .filter(|body| keeps_loop_cwd(*body, source))
                {
                    // A loop may skip or repeat its body. Preserve cwd only
                    // when an iteration has no outer-shell directory effects.
                    let incoming = incoming.invalidate_snapshot();
                    let mut cursor = node.walk();
                    for value in node.children_by_field_name("value", &mut cursor) {
                        inspect_substitutions(value, source, &incoming, targets, known_directory);
                    }
                    let variable = node.child_by_field_name("variable");
                    let incoming = if variable.is_some_and(|name| node_text(source, name) == "HOME")
                    {
                        incoming.forget_home()
                    } else {
                        incoming
                    };
                    let incoming = if let Some(name) = variable {
                        incoming
                            .update_bindings(|bindings| bindings.forget(node_text(source, name)))
                    } else {
                        incoming
                    };
                    let iteration =
                        evaluate(body, source, incoming.clone(), targets, known_directory);
                    let after_iteration = iteration.all().options();
                    let incoming = if after_iteration.inherited_home {
                        incoming
                    } else {
                        incoming.forget_home()
                    };
                    return Flow::either(incoming.map_options(|options| {
                        options.write_bindings = options
                            .write_bindings
                            .take()
                            .zip(after_iteration.write_bindings.clone())
                            .map(|(before, after)| before.join(after));
                    }));
                }
                inspect_independent_children(
                    node,
                    source,
                    Paths::Unknown(ShellOptions::default(), None),
                    targets,
                    known_directory,
                );
                return Flow::either(Paths::Unknown(ShellOptions::default(), None));
            }
            "function_definition" => return Flow::success(incoming.invalidate_snapshot()),
            "if_statement" | "c_style_for_statement" | "while_statement" | "case_statement" => {
                // Unsupported control flow loses cwd precision; independently
                // resolvable targets remain inspectable without choosing a branch.
                inspect_independent_children(
                    node,
                    source,
                    Paths::Unknown(ShellOptions::default(), None),
                    targets,
                    known_directory,
                );
                return Flow::either(Paths::Unknown(ShellOptions::default(), None));
            }
            "negated_command" => {
                if let Some(body) = node.named_child(0) {
                    let inner = evaluate(body, source, incoming, targets, known_directory);
                    return Flow {
                        success: inner.failure,
                        failure: inner.success,
                    };
                }
                return Flow::either(incoming);
            }
            "redirected_statement" => {
                if node.child_by_field_name("body").is_some() {
                    return evaluate_chain(node, source, incoming, targets, known_directory);
                }
                let cwd = match &incoming {
                    Paths::Known(states) if states.len() == 1 => Some(states[0].cwd.as_path()),
                    _ => None,
                };
                let guesses = match (cwd, incoming.command_cwd()) {
                    (Some(_), _) => Vec::new(),
                    (None, (Some(cwd), _)) => vec![cwd.to_path_buf()],
                    (None, (None, guesses)) => guesses,
                };
                (targets.on_command)(node, cwd, &guesses);
                return Flow::either(incoming.invalidate_snapshot());
            }
            "command" => {
                let (cwd, guesses) = incoming.command_cwd();
                (targets.on_command)(node, cwd, &guesses);
                let has_substitution =
                    inspect_substitutions(node, source, &incoming, targets, known_directory);
                let incoming = if changes_home(node, source) {
                    incoming.forget_home()
                } else {
                    incoming
                };
                let parts = command_parts(source, node);
                let head = parts.first().and_then(|part| literal_word(&part.text));
                let set = (head.as_deref() == Some("set")).then(|| set_options(&parts));
                let command_has_setup = || {
                    let mut cursor = node.walk();
                    let found = node.named_children(&mut cursor).any(|child| {
                        child.kind().contains("redirect") || child.kind() == "variable_assignment"
                    });
                    found
                };
                let preserves_snapshot = head.as_deref() == Some("cd")
                    || (targets.walk.track_oldpwd
                        && head.as_deref() == Some("pushd")
                        && !command_has_setup())
                    || (matches!(set, Some((SetModeChange::Unchanged, true)))
                        && !command_has_setup());
                let incoming = if preserves_snapshot && !has_substitution {
                    incoming
                } else {
                    incoming.invalidate_snapshot()
                };
                if (targets.walk.unknown_cwd_effect)(node) {
                    return Flow::either(Paths::Unknown(ShellOptions::default(), None));
                }
                let mut flow = match head.as_deref() {
                    Some(head @ ("cd" | "pushd")) => {
                        directory_change(head, &parts, incoming, targets, known_directory)
                    }
                    Some("popd") => Flow {
                        success: Paths::Unknown(
                            incoming.options(),
                            unresolved_guesses(&parts, incoming.guesses(), &targets.fallbacks),
                        ),
                        failure: incoming,
                    },
                    // Alias expansion may turn a later command into a cwd change.
                    Some("source" | "." | "eval" | "alias") | None => {
                        Flow::either(Paths::Unknown(ShellOptions::default(), None))
                    }
                    Some("set") => {
                        let flow = match set.unwrap().0 {
                            SetModeChange::Unchanged => Flow::success(incoming.clone()),
                            SetModeChange::Set(physical) => {
                                Flow::success(incoming.clone().with_physical(Some(physical)))
                            }
                            SetModeChange::Unknown => {
                                Flow::either(incoming.clone().with_physical(None))
                            }
                        };
                        let mut cursor = node.walk();
                        if node
                            .named_children(&mut cursor)
                            .any(|child| child.kind().contains("redirect"))
                        {
                            Flow {
                                success: flow.success,
                                failure: flow.failure.union(incoming),
                            }
                        } else {
                            flow
                        }
                    }
                    Some("false") => Flow::failure(incoming),
                    Some("true" | ":") => {
                        let mut cursor = node.walk();
                        if node
                            .named_children(&mut cursor)
                            .any(|child| child.kind().contains("redirect"))
                        {
                            Flow::either(incoming)
                        } else {
                            Flow::success(incoming)
                        }
                    }
                    _ => Flow::either(incoming),
                };
                // A caller can require a resolved destination rather than a
                // guess. Keep the destinations the walk actually resolved.
                if let Paths::Unknown(_, guesses) = &mut flow.success {
                    if (targets.walk.discard_guesses)(node) {
                        *guesses = None;
                    }
                }
                return flow;
            }
            _ => {}
        }
        let mut flow = evaluate_sequence(node, source, incoming, targets, known_directory);
        if targets.walk.write_checkout.is_some() {
            let update = |bindings: &mut write_cwd::Bindings| match node.kind() {
                "variable_assignment" => bindings.assign(node_text(source, node)),
                "unset_command" => {
                    let mut cursor = node.walk();
                    for child in node.named_children(&mut cursor) {
                        if let Some(name) = literal_word(node_text(source, child)) {
                            bindings.forget(&name);
                        } else {
                            bindings.forget_all();
                        }
                    }
                }
                _ => {}
            };
            if matches!(node.kind(), "variable_assignment" | "unset_command") {
                flow.success = flow.success.update_bindings(update);
                flow.failure = flow.failure.update_bindings(update);
            }
        }
        if changes_home(node, source) {
            Flow {
                success: flow.success.forget_home(),
                failure: flow.failure.forget_home(),
            }
        } else {
            flow
        }
    }
    fn evaluate_sequence(
        node: Node<'_>,
        source: &str,
        incoming: Paths,
        targets: &mut Targets<'_>,
        known_directory: &dyn Fn(&Path) -> bool,
    ) -> Flow {
        let mut flow: Option<Flow> = None;
        let mut condition = None;
        let mut asynchronous_entry = incoming.clone();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "&&" => {
                    condition = Some(Condition::And);
                    continue;
                }
                "||" => {
                    condition = Some(Condition::Or);
                    continue;
                }
                "&" => {
                    // The asynchronous list ran in a child shell. Its final cwd
                    // and options must not replace the foreground entry state.
                    flow = flow.map(|left| {
                        // Background jobs share files with the foreground shell,
                        // even though their directory changes do not carry over.
                        let entry = if left.success.snapshot_unchanged()
                            && left.failure.snapshot_unchanged()
                        {
                            asynchronous_entry.clone()
                        } else {
                            asynchronous_entry.clone().invalidate_snapshot()
                        };
                        Flow::success(entry)
                    });
                    condition = None;
                    continue;
                }
                "comment" => continue,
                _ if !child.is_named() => continue,
                _ => {}
            }
            flow = Some(match flow.take() {
                None => evaluate(child, source, incoming.clone(), targets, known_directory),
                Some(left) => match condition.take() {
                    None => {
                        asynchronous_entry = left.all();
                        evaluate(
                            child,
                            source,
                            asynchronous_entry.clone(),
                            targets,
                            known_directory,
                        )
                    }
                    Some(condition) => left.followed_by(condition, |entry| {
                        evaluate(child, source, entry, targets, known_directory)
                    }),
                },
            });
            condition = None;
        }
        flow.unwrap_or_else(|| Flow::either(incoming))
    }

    let write_bindings = walk.write_checkout.map(|_| write_cwd::Bindings::new());
    let mut targets = Targets {
        directories: Vec::new(),
        on_command,
        walk,
        // Match local shell path interpretation. A bash request cannot
        // override HOME through its env argument.
        inherited_home: std::env::home_dir().filter(|path| path.is_absolute()),
        fallbacks: std::iter::once(cwd.to_path_buf())
            .chain(fallbacks.iter().cloned())
            .collect(),
    };
    if let Some(tree) = parse_tree_best_effort(command) {
        let _ = evaluate(
            tree.root_node(),
            command,
            Paths::one(cwd.to_path_buf(), false, write_bindings),
            &mut targets,
            known_directory,
        );
    }
    targets.directories
}

fn command_parts(source: &str, node: Node<'_>) -> Vec<Part> {
    let mut out = Vec::new();
    let arguments = super::heredoc_args::arguments(node);

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "command_elements" {
            let mut element_cursor = child.walk();
            for item in child.children(&mut element_cursor) {
                if item.kind() == "command_argument_sep" || item.kind() == "redirection" {
                    continue;
                }
                out.push(item);
            }
            continue;
        }

        // Keep expansion operands even when their values are unknown. Dropping
        // `$DEST` would turn `cd $DEST` into bare `cd` and invent HOME as its cwd.
        // A bare `==` or `=~` argument and the `regex` token after it are
        // literal words to bash (see `readability`), so they stay in argv too.
        // So does every other argument, such as a process substitution.
        if arguments.contains(&child)
            || is_dynamic_node(child)
            || matches!(
                child.kind(),
                "command_name"
                    | "command_name_expr"
                    | "word"
                    | "string"
                    | "raw_string"
                    | "concatenation"
                    | "number"
                    | "regex"
                    | "=="
                    | "=~"
            )
        {
            out.push(child);
        }
    }
    // Bash passes the words after a file redirect's target to the command.
    out.extend(
        super::redirect_args::owned(node)
            .into_iter()
            .flat_map(super::redirect_args::trailing),
    );
    out.sort_by_key(Node::start_byte);
    out.into_iter()
        .map(|word| Part {
            text: node_text(source, word).to_string(),
        })
        .collect()
}

fn command_patterns(
    command: &str,
    node: Node<'_>,
    names: ExecutableNames,
    quoted_argv_time: bool,
) -> Vec<String> {
    let statement = node
        .parent()
        .filter(|parent| parent.kind() == "redirected_statement")
        .unwrap_or(node);
    let offset = statement.start_byte();
    let text = node_text(command, statement);
    if let Some(text) = without_argv_time_quotes(text, quoted_argv_time && offset == 0) {
        return host_patterns(&text, Some(0.."time".len()), names);
    }
    let head = node
        .child_by_field_name("name")
        .map(|head| head.start_byte() - offset..head.end_byte() - offset);
    host_patterns(text, head, names)
}

/// Patterns that keep the spelling of a command from hiding the words a rule
/// is keyed on.
///
/// Rules match the raw text, and the host's matcher reads a space in a rule
/// as exactly one space. So anything else between two words hides them: a
/// redirect (`git > /dev/null push --force`), a line continuation
/// (`git \⏎push`), repeated blanks or a tab. Add the argv without
/// redirects, joined by single spaces, each word spelled as written. That also
/// holds for a redirect after the last word: a rule that ends in ` *` matches
/// the raw text there, but an exact rule such as `git restore -- .` doesn't.
///
/// A rule keyed on a redirect must also see it. The raw text of the last
/// command of a redirected list, pipeline or `!` leaves out the redirect, so
/// add that command's text through the end of the redirects. For a command
/// inside a redirected compound command, such as `( echo a ) > ~/x`, add its
/// raw text followed by those redirects.
fn redirect_patterns(
    command: &str,
    node: Node<'_>,
    head: &str,
    args: &[String],
    raw: &[String],
    names: ExecutableNames,
    quoted_argv_time: bool,
) -> Vec<String> {
    let mut extra = Vec::new();
    if let Some((wrapper, _)) =
        redirect_wrapper(node).filter(|(wrapper, _)| node.parent() != Some(*wrapper))
    {
        let text = &command[node.start_byte()..wrapper.end_byte()];
        let name = node
            .child_by_field_name("name")
            .map(|name| name.start_byte() - node.start_byte()..name.end_byte() - node.start_byte());
        extra.extend(
            match without_argv_time_quotes(text, quoted_argv_time && node.start_byte() == 0) {
                Some(text) => host_patterns(&text, Some(0.."time".len()), names),
                None => host_patterns(text, name, names),
            },
        );
    }
    let argv = std::iter::once(head)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let argv = match without_argv_time_quotes(&argv, quoted_argv_time && node.start_byte() == 0) {
        Some(text) => host_patterns(&text, Some(0.."time".len()), names),
        None => host_patterns(&argv, Some(0..head.len()), names),
    };
    extra.extend(argv);
    let suffix = compound_suffix(command, node);
    if !suffix.is_empty() {
        extra.extend(raw.iter().map(|pattern| format!("{pattern} {suffix}")));
    }
    let mut out: Vec<String> = Vec::new();
    for pattern in extra {
        if !raw.contains(&pattern) && !out.contains(&pattern) {
            out.push(pattern);
        }
    }
    out
}

/// The redirects of the compound commands around `node`, as written. The
/// redirects of the statement directly around `node` are already in its raw
/// pattern.
fn compound_suffix(command: &str, node: Node<'_>) -> String {
    super::redirect_args::compound_redirects(node)
        .into_iter()
        .filter(|redirect| redirect.parent() != node.parent())
        .map(|redirect| node_text(command, redirect).trim())
        .collect::<Vec<_>>()
        .join(" ")
}

fn without_argv_time_quotes(text: &str, quoted_argv_time: bool) -> Option<String> {
    // Drop only the quotes added to parse argv, not quotes from shell code.
    text.strip_prefix(super::indirect::QUOTED_ARGV_TIME)
        .filter(|_| quoted_argv_time)
        .map(|tail| format!("time{tail}"))
}

fn node_text<'source>(source: &'source str, node: Node<'_>) -> &'source str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

enum RedirectTarget {
    /// A resolved redirect target. `input_only` is true only for a plain `<`
    /// redirect, which reads the file and never writes it. For such a
    /// redirect, `descriptor` is the descriptor it opens, when the scan can
    /// tell; other redirects don't use it.
    Path {
        path: PathBuf,
        input_only: bool,
        descriptor: Option<u32>,
    },
    /// A target through a per-process folder; `input_only` and `descriptor`
    /// as for `Path`.
    Process {
        path: ProcessPath,
        input_only: bool,
        descriptor: Option<u32>,
    },
    RelativeToUnknown,
    /// A target the scan can't spell out; `input_only` and `descriptor` as
    /// for `Path`.
    Dynamic {
        input_only: bool,
        descriptor: Option<u32>,
    },
}

pub(super) enum PathArgTarget {
    Path(PathBuf),
    /// A pattern's fixed part and the matches that lead through a symlink,
    /// and the places through a per-process folder that a word names. A line
    /// with one of those also asks for the exact command.
    Paths(Vec<PathBuf>, Vec<ProcessPath>),
    RelativeToUnknown,
    Dynamic,
    None,
}

impl PathArgTarget {
    fn process(path: ProcessPath) -> Self {
        Self::Paths(Vec::new(), vec![path])
    }
}

/// Report one redirect target as an external-directory ask, or note that its
/// directory is unknown.
fn push_redirect_target(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    project_root: &Path,
    read_exemption: Option<ReadExemption<'_>>,
    unknown_cwd: &mut bool,
    target: RedirectTarget,
) {
    // An input file the line may write through a descriptor alias counts as
    // written (see `descriptor_aliases`).
    let reads_only = |input_only: bool, descriptor: Option<u32>| {
        input_only && !super::descriptor_aliases::reopens(descriptor)
    };
    match target {
        RedirectTarget::Path {
            path,
            input_only,
            descriptor,
        } => {
            let operation = redirect_operation(reads_only(input_only, descriptor));
            escape_arguments::collect_redirect(&path, operation);
            push_external_path(asks, seen, project_root, &path, operation, read_exemption);
        }
        RedirectTarget::Process {
            path,
            input_only,
            descriptor,
        } => {
            *unknown_cwd = true;
            let operation = redirect_operation(reads_only(input_only, descriptor));
            path.push(asks, seen, operation, GrantKind::File);
        }
        RedirectTarget::RelativeToUnknown => *unknown_cwd = true,
        // A target the scan can't spell out (`echo hi > "$FOO/bar"`) may be
        // anywhere, so a write to it asks for the exact command. Reading
        // one asks nothing more, unless the line may write its input files
        // through a descriptor alias.
        RedirectTarget::Dynamic {
            input_only,
            descriptor,
        } if !reads_only(input_only, descriptor) => *unknown_cwd = true,
        RedirectTarget::Dynamic { .. } => scan_report::note(Reason::Dynamic, None),
    }
}

/// Whether a redirect bash applies to `command`, its own or one on an
/// enclosing compound command or function, can create or change a file: an
/// output redirect to anything but a device such as /dev/null, including a
/// target the scan can't spell out. Copying, moving or closing a descriptor
/// (`2>&1`, `>&2-`, `>&-`) and reading input write nothing.
fn redirect_writes(source: &str, command: Node<'_>) -> bool {
    super::redirect_args::owned(command)
        .into_iter()
        .chain(super::redirect_args::compound_redirects(command))
        .any(|redirect| writes_file(source, redirect))
}

pub(super) fn writes_file(source: &str, redirect: Node<'_>) -> bool {
    let mut cursor = redirect.walk();
    if redirect.kind() == "heredoc_redirect" {
        let redirects: Vec<_> = redirect
            .children_by_field_name("redirect", &mut cursor)
            .collect();
        return redirects
            .into_iter()
            .any(|inner| writes_file(source, inner));
    }
    if redirect.kind() != "file_redirect" {
        return false;
    }
    let operator = redirect
        .children(&mut cursor)
        .find(|child| !child.is_named())
        .map(|child| child.kind());
    let target = redirect
        .child_by_field_name("destination")
        .map(|target| unquote(node_text(source, target)));
    let descriptor = |target: &str| {
        let digits = target.strip_suffix('-').unwrap_or(target);
        target == "-" || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    };
    match operator {
        None | Some("<" | "<&" | ">&-" | "<&-") => false,
        Some(">&") => target.is_none_or(|target| !descriptor(&target)),
        Some(_) => target.is_none_or(|target| !is_device_file(&target)),
    }
}

/// Visit the targets of the redirects bash applies to `command`: those
/// written on the command itself and those of the statement that wraps it.
fn collect_redirection_targets(
    source: &str,
    command: Node<'_>,
    cwd: Option<&Path>,
    mut on_target: impl FnMut(RedirectTarget),
) {
    if let Some((parent, body)) = redirect_wrapper(command) {
        let mut cursor = parent.walk();
        for child in parent.children(&mut cursor) {
            if child != body {
                collect_redirection_targets_from_node(source, child, cwd, &mut on_target);
            }
        }
    }
    let mut cursor = command.walk();
    for child in command.children(&mut cursor) {
        collect_redirection_targets_from_node(source, child, cwd, &mut on_target);
    }
}

pub(super) fn redirect_wrapper(command: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    // In tree-sitter-bash, redirects on `echo hi > /tmp/out` are siblings of
    // the `command` node, wrapped inside `redirected_statement`. Walking
    // `command.children` would miss them. Lists, pipelines and `!` can also
    // carry this wrapper: only their last command owns the trailing
    // redirect, in the directory in effect for that command.
    let mut body = command;
    while let Some(parent) = body.parent() {
        match parent.kind() {
            "redirected_statement" if parent.child_by_field_name("body") == Some(body) => {
                return Some((parent, body));
            }
            "list" | "pipeline" | "negated_command" if is_last_named_child(parent, body) => {
                body = parent
            }
            _ => break,
        }
    }
    None
}

fn is_last_named_child(parent: Node<'_>, child: Node<'_>) -> bool {
    parent
        .named_child_count()
        .checked_sub(1)
        .and_then(|last| parent.named_child(last as u32))
        .is_some_and(|last| last.id() == child.id())
}

fn collect_statement_redirects(
    source: &str,
    statement: Node<'_>,
    cwd: Option<&Path>,
    mut on_target: impl FnMut(RedirectTarget),
) {
    if statement.kind() == "file_redirect" {
        collect_redirection_targets_from_node(source, statement, cwd, &mut on_target);
    } else {
        let mut cursor = statement.walk();
        for redirect in statement.children_by_field_name("redirect", &mut cursor) {
            collect_redirection_targets_from_node(source, redirect, cwd, &mut on_target);
        }
    }
}

fn collect_redirection_targets_from_node(
    source: &str,
    node: Node<'_>,
    cwd: Option<&Path>,
    on_target: &mut impl FnMut(RedirectTarget),
) {
    collect_redirect_targets_with(source, node, &|text| path_arg_target(text, cwd), on_target);
}

fn collect_redirect_targets_with(
    source: &str,
    node: Node<'_>,
    resolve: &impl Fn(&str) -> PathArgTarget,
    on_target: &mut impl FnMut(RedirectTarget),
) {
    if node.kind() == "heredoc_redirect" {
        // A file redirect after the opener belongs to this command. Pipeline
        // stages and right-hand `&&`/`||` statements have their own commands.
        let mut cursor = node.walk();
        for redirect in node.children_by_field_name("redirect", &mut cursor) {
            if redirect.kind() == "file_redirect" {
                collect_redirect_targets_with(source, redirect, resolve, on_target);
            }
        }
    }

    if matches!(
        node.kind(),
        "file_redirect" | "heredoc_redirect" | "herestring_redirect" | "redirection"
    ) {
        let mut cursor = node.walk();
        let file_redirect = node.kind() == "file_redirect";
        // Words after the target are the command's arguments, not files.
        let arguments = super::redirect_args::trailing(node);
        let input_only =
            file_redirect && node.children(&mut cursor).any(|child| child.kind() == "<");
        // `N<` opens descriptor N, a bare `<` descriptor 0. A descriptor
        // named some other way (`{fd}<`) can't be told.
        let descriptor = match node.child_by_field_name("descriptor") {
            Some(number) => node_text(source, number).parse::<u32>().ok(),
            None => Some(0),
        };
        let number_is_path = file_redirect
            && !node
                .children(&mut cursor)
                .any(|child| matches!(child.kind(), ">&" | "<&" | ">&-" | "<&-"));
        for child in node.children(&mut cursor) {
            if arguments.contains(&child) {
                continue;
            }
            if is_dynamic_node(child) {
                // Only a file redirect opens its target; a here-string's
                // text is input.
                if file_redirect {
                    on_target(RedirectTarget::Dynamic {
                        input_only,
                        descriptor,
                    });
                }
                continue;
            }
            if matches!(
                child.kind(),
                "word" | "file" | "raw_string" | "string" | "concatenation" | "ansi_c_string"
            ) || (number_is_path && child.kind() == "number")
            {
                let text = node_text(source, child);
                match resolve(text) {
                    PathArgTarget::Path(path) => on_target(RedirectTarget::Path {
                        path,
                        input_only,
                        descriptor,
                    }),
                    PathArgTarget::Paths(paths, process) => {
                        for path in paths {
                            on_target(RedirectTarget::Path {
                                path,
                                input_only,
                                descriptor,
                            })
                        }
                        for path in process {
                            on_target(RedirectTarget::Process {
                                path,
                                input_only,
                                descriptor,
                            })
                        }
                    }
                    PathArgTarget::RelativeToUnknown => {
                        on_target(RedirectTarget::RelativeToUnknown);
                    }
                    PathArgTarget::Dynamic if file_redirect => on_target(RedirectTarget::Dynamic {
                        input_only,
                        descriptor,
                    }),
                    PathArgTarget::Dynamic | PathArgTarget::None => {}
                }
            }
        }
        return;
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_redirect_targets_with(source, child, resolve, on_target);
    }
}

fn is_dynamic_node(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "expansion" | "command_substitution" | "simple_expansion"
    )
}

fn pushd_directory_word(word: &str, options_ended: bool) -> bool {
    let negative_index = word
        .strip_prefix('-')
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()));
    word != "-"
        && !word.starts_with('+')
        && !negative_index
        && (options_ended || !word.starts_with('-'))
}

/// Follow directory changes, marking an unknowable destination as unknown
/// until an absolute literal change (or bare `cd` to HOME) restores the base.
/// A destination through a per-process folder is kept, so that the caller can
/// ask for it; the caller then marks it as unknown.
/// `cdpath` tells whether the shell may search `CDPATH` for a relative
/// operand. `settled` tells whether a folder is on disk when the change
/// runs as it is now (see [`cd_destination`]).
fn track_cwd_change(
    head: &str,
    parts: &[Part],
    home: Option<&Path>,
    cdpath: bool,
    settled: super::created_links::Settled<'_>,
    scan_cwd: &mut Option<PathBuf>,
    directory_stack: &mut super::tracked_cwd::DirStack,
) {
    let target = |cwd: &Option<PathBuf>, options_ended| {
        let cwd = cwd.as_deref();
        path_args(parts)
            .next()
            .filter(|arg| !(cdpath && searches_cdpath(&unquote(arg))))
            .and_then(|arg| match crate::bash_parse::decode_literal_word(arg) {
                Some(text) => Some(text),
                // A pattern may match no folder or several.
                None => expanded_text(arg, cwd)
                    .ok()
                    .filter(|text| !text.contains(['*', '?', '['])),
            })
            .filter(|text| pushd_directory_word(text, options_ended))
            .and_then(|text| cd_text_destination(&text, cwd, false, settled))
    };
    match head {
        "cd" => {
            let Some(words) = cd_words(parts) else {
                // A word with an expansion or a glob may give no argument,
                // several, or an option, so where `cd` goes can't be told.
                *scan_cwd = None;
                return;
            };
            let physical = cd_physical(&words);
            let cwd = scan_cwd.as_deref();
            match cd_operands(&words) {
                // A bare `cd` goes to the home directory.
                [] => {
                    *scan_cwd =
                        home.and_then(|home| cd_destination(home.to_owned(), physical, settled))
                }
                // With more than one operand bash 5 refuses ("too many
                // arguments") and stays where it was, while bash 3.2 (macOS's
                // `/bin/bash`) enters the first one. Reading it as a `cd` to
                // the first operand covers both: the caller keeps the old
                // directory wherever a failed `cd` lets the line go on.
                // `cd -` goes to OLDPWD, which the scan doesn't follow.
                [CdWord::Literal(word), ..] if word == "-" => *scan_cwd = None,
                [CdWord::Literal(word), ..] if cdpath && searches_cdpath(word) => *scan_cwd = None,
                [CdWord::Literal(word), ..] => {
                    *scan_cwd = cd_text_destination(word, cwd, physical, settled);
                }
                [CdWord::Expanded(raw), ..] => {
                    *scan_cwd = expanded_text(raw, cwd)
                        .ok()
                        .and_then(|text| cd_text_destination(&text, cwd, physical, settled));
                }
            }
        }
        "pushd" => {
            let mut args = parts
                .iter()
                .skip(1)
                .map(|part| part.text.as_str())
                .peekable();
            let options_ended = args
                .next_if(|raw| crate::bash_parse::decode_literal_word(raw).as_deref() == Some("--"))
                .is_some();
            let rotates = args.any(|arg| !pushd_directory_word(&unquote(arg), options_ended))
                || path_args(parts).count() != 1;
            let next = if rotates {
                None
            } else {
                target(scan_cwd, options_ended)
            };
            let process = next.as_deref().and_then(ProcessPath::of).is_some();
            let next = next.filter(|path| process || path.is_dir());
            if process || next.is_none() {
                // Rotation reorders the stack rather than pushing the old cwd.
                // Unmodeled forms cannot leave saved entries that a later popd
                // might mistake for a known directory.
                directory_stack.forget();
                *scan_cwd = next;
            } else {
                directory_stack.push(std::mem::replace(scan_cwd, next));
            }
        }
        "popd" => {
            if parts.len() == 1 {
                match directory_stack.pop() {
                    super::tracked_cwd::Popped::To(dir) => *scan_cwd = dir,
                    // "directory stack empty": bash stays where it was.
                    super::tracked_cwd::Popped::Empty => {}
                    super::tracked_cwd::Popped::Unknown => *scan_cwd = None,
                }
            } else {
                directory_stack.forget();
                *scan_cwd = None;
            }
        }
        _ => {}
    }
}

/// Whether `node` may run code in this shell that the scan doesn't read,
/// which can define functions (an `exit` that doesn't end the shell), turn
/// builtins off or push directories: a sourced file, `eval`, `enable`,
/// `alias`, or `command` running one of those. A head the scan can't read
/// counts too.
fn runs_unseen_code(readable: &super::readability::Readable, source: &str, node: Node<'_>) -> bool {
    const UNSEEN: &[&str] = &[".", "source", "eval", "enable", "alias", "builtin"];
    match readable.head(node) {
        None => true,
        Some("command") => command_parts(source, node).iter().skip(1).any(|part| {
            crate::bash_parse::decode_literal_word(&part.text)
                .is_none_or(|word| UNSEEN.contains(&word.as_str()))
        }),
        Some(head) => UNSEEN.contains(&head),
    }
}

/// Whether a later stage of the pipeline around `node` may open the files
/// whose names `node` prints.
fn pipes_names_on(node: Node<'_>, source: &str) -> bool {
    let mut outer = node.parent();
    while let Some(parent) = outer.filter(|parent| parent.kind() != "pipeline") {
        outer = parent.parent();
    }
    outer.is_some_and(|pipeline| {
        let text = node_text(source, pipeline);
        ["xargs", "while", "parallel", "for ", "$(", "`"]
            .iter()
            .any(|word| text.contains(word))
    })
}

/// Follows the directory change of `command cd ...`, `command pushd ...` or
/// `command popd ...` (also behind further `command` words), given the words
/// of the `command` call. `-v` and `-V` only print, and any other program
/// runs in a child process. A word the scan can't read as a literal could
/// name one of these builtins, and an option it doesn't model could change
/// how the rest is read, so both leave the directory unknown.
fn track_command_cwd_change(
    parts: &[Part],
    home: Option<&Path>,
    cdpath: bool,
    settled: super::created_links::Settled<'_>,
    scan_cwd: &mut Option<PathBuf>,
    directory_stack: &mut super::tracked_cwd::DirStack,
) {
    for (index, part) in parts.iter().enumerate().skip(1) {
        let word = crate::bash_parse::parse(&part.text).and_then(|mut parsed| {
            let single =
                parsed.args.len() == 1 && parsed.appends_to.is_none() && parsed.heredoc.is_none();
            single.then(|| parsed.args.remove(0))
        });
        match word.as_deref() {
            Some("command") => {}
            Some(name @ ("cd" | "pushd" | "popd")) => {
                track_cwd_change(
                    name,
                    &parts[index..],
                    home,
                    cdpath,
                    settled,
                    scan_cwd,
                    directory_stack,
                );
                return;
            }
            Some("-v" | "-V") => return,
            Some(word) if !word.starts_with('-') => return,
            _ => {
                directory_stack.forget();
                *scan_cwd = None;
                return;
            }
        }
    }
}

/// One argument word of `cd` that bash passes as exactly one argument.
enum CdWord<'a> {
    /// A word without expansions, after quote removal.
    Literal(String),
    /// A word that is not an option and whose expansions give one word: an
    /// unquoted tilde prefix, or `$HOME` and `$PWD` inside double quotes.
    /// Kept as written for [`path_arg_target`].
    Expanded(&'a str),
}

/// The words after `cd`, or `None` when one of them has an expansion that
/// may give no argument, several, or an option (`$x` unquoted, `"$@"`,
/// `${x}`, `$(…)`, backquotes, a glob).
fn cd_words(parts: &[Part]) -> Option<Vec<CdWord<'_>>> {
    parts
        .iter()
        .skip(1)
        .map(|part| {
            let raw = part.text.as_str();
            if let Some(word) = crate::bash_parse::decode_literal_word(raw) {
                Some(CdWord::Literal(word))
            } else if (unquoted_tilde_prefix(raw)
                && crate::bash_parse::decode_literal_word(&format!("\\{raw}")).is_some())
                || quoted_home_or_pwd(raw)
            {
                Some(CdWord::Expanded(raw))
            } else {
                None
            }
        })
        .collect()
}

/// Whether every expansion in `raw` is `$HOME`, `${HOME}`, `$PWD` or
/// `${PWD}` inside double quotes, so the word stays one argument, and the
/// word can't start with `-` (HOME doesn't; PWD is absolute).
fn quoted_home_or_pwd(raw: &str) -> bool {
    let home_is_safe = std::env::var("HOME").is_ok_and(|home| !home.starts_with('-'));
    let mut rest = raw;
    let mut plain = String::new();
    let mut quoted = false;
    let mut found = false;
    while let Some(ch) = rest.chars().next() {
        if quoted && ch == '$' {
            let Some((name, after)) = ["$HOME", "${HOME}", "$PWD", "${PWD}"]
                .into_iter()
                .filter_map(|name| Some((name, rest.strip_prefix(name)?)))
                .find(|(name, after)| {
                    name.ends_with('}')
                        || !after
                            .starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
                })
            else {
                return false;
            };
            if name.contains("HOME") && !home_is_safe {
                return false;
            }
            plain.push('x');
            found = true;
            rest = after;
            continue;
        }
        if ch == '\\' {
            plain.push(ch);
            rest = &rest[1..];
            if let Some(next) = rest.chars().next() {
                plain.push(next);
                rest = &rest[next.len_utf8()..];
            }
            continue;
        }
        if ch == '\'' && !quoted {
            let Some(end) = rest[1..].find('\'') else {
                return false;
            };
            plain.push_str(&rest[..end + 2]);
            rest = &rest[end + 2..];
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    found && crate::bash_parse::decode_literal_word(&plain).is_some()
}

/// The operands of a `cd` call: options end at `--` or at the first word
/// that is not an option, and every word after that is an operand.
fn cd_operands<'w, 'a>(words: &'w [CdWord<'a>]) -> &'w [CdWord<'a>] {
    for (index, word) in words.iter().enumerate() {
        match word {
            CdWord::Literal(word) if word == "--" => return &words[index + 1..],
            CdWord::Literal(word) if word.starts_with('-') && word.len() > 1 => {}
            _ => return &words[index..],
        }
    }
    &[]
}

/// Whether a `cd` with these words follows symlinks physically: its last
/// `-L` or `-P` option, logical by default. The line can't turn on
/// `set -o physical` (that `set` is unreadable), and the bash tool's shell
/// can't inherit it (`SHELLOPTS` is refused).
fn cd_physical(words: &[CdWord<'_>]) -> bool {
    let mut physical = false;
    for word in words {
        match word {
            CdWord::Literal(word) if word == "--" => break,
            CdWord::Literal(word) if word.starts_with('-') && word.len() > 1 => {
                for flag in word.chars().skip(1) {
                    match flag {
                        'L' => physical = false,
                        'P' => physical = true,
                        _ => {}
                    }
                }
            }
            _ => break,
        }
    }
    physical
}

/// [`cd_destination`] for an operand after quote removal and expansion.
fn cd_text_destination(
    text: &str,
    cwd: Option<&Path>,
    physical: bool,
    settled: super::created_links::Settled<'_>,
) -> Option<PathBuf> {
    cd_destination(cd_joined(text, cwd)?, physical, settled)
}

/// The `cd` operand `text`, after quote removal and expansion, as an
/// absolute path that still has its `..`.
fn cd_joined(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let text = match super::msys_path::to_native(text) {
        super::msys_path::Native::Same => text.to_owned(),
        super::msys_path::Native::Mapped(native) => native,
        super::msys_path::Native::Unknown => return None,
    };
    if drive_relative(&text) {
        return None;
    }
    let joined = joined_path(&text, cwd)?;
    (!super::msys_path::leaves_root(&joined)).then_some(joined)
}

/// `$PWD` after `cd` to `joined`, the operand joined to the old `$PWD`.
/// Bash's default `cd -L` folds `..` against `$PWD` as text before any
/// symlink is followed: with `deep -> sub/inner`, `cd deep/..` enters the
/// project folder, not `sub`, and after `cd deep` a `cd ..` does the same.
/// `cd -P` follows links the way the kernel does, and `$PWD` gets the
/// physical path. `resolve` follows the links.
fn cd_pwd(
    joined: &Path,
    physical: bool,
    resolve: impl FnOnce(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if physical {
        resolve(joined)
    } else {
        Some(super::normalize_path(joined))
    }
}

/// The directory, as `$PWD` spells it, that `cd` enters for `joined` (see
/// [`cd_pwd`]), also when that leads through a per-process folder; `None`
/// when the scan can't tell. When the folded path can't be entered (it
/// doesn't exist, its permissions refuse it, or the line removed, renamed
/// or locked it first), bash passes the operand to `chdir` unchanged, which
/// follows links as the kernel does. So where the two readings differ, the
/// folded one counts only when that folder can be entered now and `settled`
/// tells that nothing in the line can change it before the `cd` runs.
fn cd_destination(
    joined: PathBuf,
    physical: bool,
    settled: super::created_links::Settled<'_>,
) -> Option<PathBuf> {
    if ProcessPath::of(&joined).is_some() {
        let folded = super::normalize_path(&joined);
        let entered = !physical
            && match resolve_physical(&folded) {
                Some(place) => cd_fallback::can_enter(&folded) && settled(&[&folded, &place]),
                None => ProcessPath::of(&folded).is_some(),
            };
        return Some(if entered { folded } else { joined });
    }
    let pwd = cd_pwd(&joined, physical, resolve_physical)?;
    if physical {
        return Some(pwd);
    }
    let folded = resolve_physical(&pwd)?;
    if folded == resolve_physical(&joined)?
        || (cd_fallback::can_enter(&pwd) && settled(&[&pwd, &folded]))
    {
        Some(pwd)
    } else {
        None
    }
}

/// Whether bash searches `CDPATH` for the `cd` or `pushd` operand `word`
/// (after quote removal): any relative operand whose first component is
/// not `.` or `..`.
fn searches_cdpath(word: &str) -> bool {
    let first = word.split('/').next().unwrap_or("");
    !word.is_empty() && !word.starts_with('/') && first != "." && first != ".."
}

/// What the command `head` (with its words `parts`), which may change names,
/// changes when run in one of `bases`: the names its path operands give,
/// when they say (see `line_order::operand_changes`), else anything.
fn changed_names(
    head: &str,
    parts: &[Part],
    bases: &[Option<&Path>],
) -> Vec<super::line_order::Changed> {
    use super::line_order::Changed;
    let Some(around) = super::line_order::operand_changes(head) else {
        return vec![Changed::Anything];
    };
    let words: Vec<&str> = parts[1..].iter().map(|part| part.text.as_str()).collect();
    let mut texts: Vec<Option<String>> = path_args(parts)
        .map(crate::bash_parse::decode_literal_word)
        .collect();
    texts.extend(
        super::option_paths::option_paths(head, &words)
            .into_iter()
            .map(|path| match path {
                super::option_paths::OptionPath::Literal(text) => Some(text),
                _ => None,
            }),
    );
    let mut out = Vec::new();
    for text in texts {
        for cwd in bases {
            let joined = text.as_deref().and_then(|text| joined_path(text, *cwd));
            // The name itself, not where a link at it leads: `rm lnk`
            // removes the link.
            let entry = joined.as_deref().and_then(|joined| {
                let parent = resolve_physical(joined.parent()?)?;
                Some(parent.join(joined.file_name()?))
            });
            match (joined, entry) {
                (Some(joined), Some(entry)) => {
                    out.push(Changed::Path {
                        path: super::normalize_path(&joined),
                        around,
                    });
                    out.push(Changed::Path {
                        path: entry,
                        around,
                    });
                }
                _ => return vec![Changed::Anything],
            }
        }
    }
    out
}

/// The words bash's commands may read as paths: every word not spelled as
/// an option (after quote removal), every word after `--`, and every word
/// after the first operand. The BSD tools on macOS, and GNU ones under
/// `POSIXLY_CORRECT`, stop reading options at the first operand, so
/// `rm -r a -/../x` removes `-/../x` there; GNU reads such a word as
/// options, so on Linux this may check a word that names no file.
fn path_args(parts: &[Part]) -> impl Iterator<Item = &str> {
    let head = parts.first().map(|part| part.text.as_str()).unwrap_or("");
    let mut operands = false;
    parts.iter().skip(1).filter_map(move |part| {
        if operands {
            return Some(part.text.as_str());
        }
        let word = crate::bash_parse::decode_literal_word(&part.text)
            .unwrap_or_else(|| unquote(&part.text));
        if word == "--" {
            operands = true;
            None
        } else if word == "-" || (head == "chmod" && chmod_mode(&word)) {
            // `-` is an operand (standard input for most tools), and the
            // mode is chmod's first operand, even when spelled `-w`.
            operands = true;
            None
        } else if word.starts_with('-') {
            None
        } else {
            operands = true;
            Some(part.text.as_str())
        }
    })
}

/// Whether `word` is a symbolic chmod mode that starts with `-` or `+`
/// (`+x`, `-w`, `+rwx,-s`): letters no chmod option uses.
fn chmod_mode(word: &str) -> bool {
    word.len() > 1
        && word.starts_with(['-', '+'])
        && word[1..]
            .chars()
            .all(|ch| "rwxXstugoa=+-,01234567".contains(ch))
}

#[cfg(test)]
fn arg_path(arg: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    match path_arg_target(arg, cwd) {
        PathArgTarget::Path(path) => Some(path),
        PathArgTarget::Paths(..)
        | PathArgTarget::RelativeToUnknown
        | PathArgTarget::Dynamic
        | PathArgTarget::None => None,
    }
}

/// The file a path argument `word` names when the shell is in `cwd`. Only the
/// Unix symlink tests use it.
#[cfg(all(test, unix))]
pub(super) fn path_target_for_tests(word: &str, cwd: &Path) -> Option<PathBuf> {
    arg_path(word, Some(cwd))
}

/// Follows the `cd`, `pushd` or `popd` call `words` (unquoted words) from
/// `cwd`, with no HOME and no CDPATH.
#[cfg(all(test, unix))]
pub(super) fn change_directory_for_tests(words: &[&str], cwd: &mut Option<PathBuf>) {
    let parts: Vec<Part> = words
        .iter()
        .map(|word| Part {
            text: (*word).to_owned(),
        })
        .collect();
    track_cwd_change(
        words[0],
        &parts,
        None,
        false,
        &|_| true,
        cwd,
        &mut Default::default(),
    );
}

fn path_arg_target(arg: &str, cwd: Option<&Path>) -> PathArgTarget {
    path_arg_target_from(arg, cwd, cwd)
}

/// The target of the argument word `arg`, which bash expands in `cwd` and
/// the command reads from the folder `base` when the result is relative
/// (`tar -C a -C b` reads `b` from `a`).
pub(super) fn path_arg_target_from(
    arg: &str,
    cwd: Option<&Path>,
    base: Option<&Path>,
) -> PathArgTarget {
    // A word without expansions or glob characters is exactly its decoded
    // text, whatever quoting spells it (`$'\x2e\x2e'`, `'$x'`).
    if let Some(text) = crate::bash_parse::decode_literal_word(arg) {
        return literal_path_target(&text, base);
    }
    match expanded_text(arg, cwd) {
        Ok(text) => path_text_target(&text, base, true),
        Err(target) => target,
    }
}

/// The text bash makes of the argument word `arg` before globbing: quotes
/// removed (ANSI-C quotes decoded), and a tilde prefix, `$HOME` and `$PWD`
/// expanded. Any other expansion makes it `Dynamic`; a word whose start
/// the scan can't tell is `RelativeToUnknown`.
pub(super) fn expanded_text(arg: &str, cwd: Option<&Path>) -> Result<String, PathArgTarget> {
    // An escape the scan doesn't decode may give any text.
    let arg = crate::bash_parse::requote_ansi_c(arg).ok_or(PathArgTarget::RelativeToUnknown)?;
    let unquoted = unquote(&arg);
    // Bash expands a tilde prefix only when it is unquoted; `'~root/f'` names
    // a folder called `~root` in the working directory.
    let tilde_expands = unquoted_tilde_prefix(&arg);
    let expanded = if tilde_expands {
        expand_tilde_prefix(&unquoted)
    } else if unquoted.starts_with('~') {
        // Keep a quoted or escaped `~` from being read as HOME below.
        Some(format!("./{unquoted}"))
    } else {
        Some(unquoted)
    };
    let Some(text) = expanded else {
        // The word names a directory the scanner cannot determine, so its
        // location is unknown in the same way as a path after a dynamic cd.
        return Err(PathArgTarget::RelativeToUnknown);
    };
    let text = home(&text, cwd);
    if dynamic(&text) {
        if per_process_prefix(&text) {
            return Err(PathArgTarget::RelativeToUnknown);
        }
        scan_report::note(Reason::Dynamic, Some(&arg));
        return Err(PathArgTarget::Dynamic);
    }
    Ok(text)
}

/// Whether the fixed text before the first expansion in `text` may lead
/// into one of the folders the kernel gives each process for itself,
/// `/proc` or `/dev/fd`. Such a path leads through the shell's own folders,
/// which the scan can't place, whatever the expansion gives:
/// `/proc/$$/cwd/..` climbs out of the shell's working folder. The names
/// are read in turn, folding `.`, `..` and repeated slashes, and the path
/// counts once any prefix of it names one of those folders, so a later
/// `..` can't fold it away (`/dev/fd/../cwd` is `/proc/self/cwd`). The
/// last name, which the expansion may continue, counts when it starts
/// like one (`/proc$x`).
fn per_process_prefix(text: &str) -> bool {
    let fixed = &text[..text.find(['$', '`']).unwrap_or(text.len())];
    let Some(rest) = fixed.strip_prefix('/') else {
        return false;
    };
    let reaches = |names: &[&str]| matches!(names, ["proc", ..] | ["dev", "fd", ..]);
    let (complete, partial) = rest.rsplit_once('/').unwrap_or(("", rest));
    let mut names = Vec::new();
    for name in complete.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            name => names.push(name),
        }
        if reaches(&names) {
            return true;
        }
    }
    match names.as_slice() {
        [] => partial.starts_with("proc"),
        ["dev"] => partial.starts_with("fd"),
        _ => false,
    }
}

/// The target of a word bash passes as exactly `text`, with no expansion
/// and no glob left in it.
pub(super) fn literal_path_target(text: &str, cwd: Option<&Path>) -> PathArgTarget {
    path_text_target(text, cwd, false)
}

/// Resolves a path after quote removal and expansion. `pattern` is true when
/// `*`, `?` and `[` in `text` may be glob characters.
fn path_text_target(text: &str, cwd: Option<&Path>, pattern: bool) -> PathArgTarget {
    // Check the raw string BEFORE PathBuf construction/canonicalization:
    // - on Linux /dev/stderr etc. are symlinks (/proc/self/fd/2 -> /dev/pts/0)
    //   that no longer match the allowlist once resolved;
    // - on Windows, `cwd.join("/dev/null")` mangles the path to `C:\dev\null`,
    //   so a PathBuf-based check never matches (the PR #107 tests failed on
    //   Windows CI for exactly this reason). The agent typed a POSIX device
    //   path; match it as the string it is.
    if is_device_file(text) {
        return PathArgTarget::None;
    }
    let text = match super::msys_path::to_native(text) {
        super::msys_path::Native::Same => std::borrow::Cow::Borrowed(text),
        super::msys_path::Native::Mapped(native) => std::borrow::Cow::Owned(native),
        super::msys_path::Native::Unknown => return PathArgTarget::RelativeToUnknown,
    };
    let text = text.as_ref();
    if cwd.is_none() && !text.is_empty() && !Path::new(text).is_absolute() {
        return PathArgTarget::RelativeToUnknown;
    }

    let (fixed, has_glob) = if pattern {
        let Some(prefix) = glob_prefix(text) else {
            // The matches may lie anywhere, inside the project or not, so
            // this asks like a path in an unknown directory.
            return PathArgTarget::RelativeToUnknown;
        };
        (prefix, prefix.len() < text.len())
    } else {
        (text, false)
    };
    if is_device_file(fixed) {
        return PathArgTarget::None;
    }
    if drive_relative(fixed) {
        return PathArgTarget::RelativeToUnknown;
    }
    let Some(joined) = joined_path(fixed, cwd) else {
        return PathArgTarget::None;
    };
    if super::msys_path::leaves_root(&joined) {
        return PathArgTarget::RelativeToUnknown;
    }
    let through = |path: &Path| {
        ProcessPath::of(path).map_or(PathArgTarget::RelativeToUnknown, PathArgTarget::process)
    };
    let resolved = resolve_physical(&joined);
    if !has_glob {
        return resolved.map_or_else(|| through(&joined), PathArgTarget::Path);
    }
    // The folder whose names the pattern matches first. Its final `/` stands
    // for everything in it.
    let start = fixed.rfind('/').map_or(0, |slash| slash + 1);
    let Some(folder) = joined_path(&fixed[..start], cwd) else {
        return PathArgTarget::None;
    };
    let Some(folder) = resolve_physical(&folder) else {
        return through(&folder);
    };
    let name = text[start..].split('/').next().unwrap_or_default();
    if let Some(path) = ProcessPath::in_proc(&folder, name) {
        return PathArgTarget::process(path);
    }
    // The pattern's matches can't be listed while a link the line creates
    // may be among them. The fixed start of a name, such as `lnk*`, can
    // itself be a link into a process folder, but no other unknown place.
    if super::created_links::active() || (resolved.is_none() && ProcessPath::of(&joined).is_none())
    {
        return through(&joined);
    }
    // A match that is a symlink leads wherever the link points, so check
    // the names the pattern matches now as well as its fixed part.
    let (matches, mut process) = super::glob_matches::linked_matches(&folder, &text[start..]);
    let Some(matches) = matches else {
        // The process places known without the rest of the listing stay.
        process.extend(ProcessPath::of(&joined));
        return if process.is_empty() {
            PathArgTarget::RelativeToUnknown
        } else {
            PathArgTarget::Paths(Vec::new(), process)
        };
    };
    let mut paths = Vec::from_iter(resolved);
    let mut unknown = false;
    for path in matches {
        if let Some(resolved) = resolve_physical(&path) {
            paths.push(resolved);
        } else if let Some(path) = ProcessPath::of(&path) {
            process.push(path);
        } else {
            unknown = true;
        }
    }
    if process.is_empty() && (unknown || paths.is_empty()) {
        return PathArgTarget::RelativeToUnknown;
    }
    scan_report::pattern(&folder, &paths);
    PathArgTarget::Paths(paths, process)
}

/// `text` as an absolute path, read from `cwd`; `None` when it is relative
/// and `cwd` is unknown.
pub(super) fn joined_path(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = PathBuf::from(text);
    if path.is_absolute() {
        Some(path)
    } else {
        cwd.map(|cwd| super::msys_path::join(cwd, &path))
    }
}

/// Whether `text` is a Windows path such as `C:dir`, relative to the current
/// folder of drive `C:`, which the scan doesn't know. Git Bash reads an
/// unquoted `C:\dir` that way, since its backslash escapes the next letter.
fn drive_relative(text: &str) -> bool {
    #[cfg(windows)]
    {
        let path = Path::new(text);
        matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        ) && !path.has_root()
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

/// Bash's quote removal for one word: quotes go, and a backslash outside
/// single quotes escapes the next character the way bash reads it (inside
/// double quotes only before `$`, a backquote, `"`, `\` or a newline). This
/// holds for Git Bash on Windows too, where an unquoted `C:\dir` is `C:dir`.
/// Expansions (`$x`, `$'…'`, backquotes) and glob characters are kept as
/// written, so a caller can still tell a dynamic word or a pattern.
pub(super) fn unquote(text: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Quote {
        Single,
        Double,
        AnsiC,
    }
    let mut out = String::with_capacity(text.len());
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) if ch == '\'' => quote = None,
            Some(Quote::Single) => out.push(ch),
            Some(Quote::AnsiC) => match ch {
                '\'' => quote = None,
                '\\' => {
                    out.push(ch);
                    out.extend(chars.next());
                }
                _ => out.push(ch),
            },
            Some(Quote::Double) => match ch {
                '"' => quote = None,
                '\\' => match chars.peek() {
                    Some('$' | '`' | '"' | '\\') => out.extend(chars.next()),
                    Some('\n') => {
                        chars.next();
                    }
                    _ => out.push(ch),
                },
                _ => out.push(ch),
            },
            None => match ch {
                '\'' => quote = Some(Quote::Single),
                '"' => quote = Some(Quote::Double),
                '$' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    out.push('$');
                    quote = Some(Quote::AnsiC);
                }
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(escaped) => out.push(escaped),
                    None => out.push(ch),
                },
                _ => out.push(ch),
            },
        }
    }
    out
}

fn home(text: &str, cwd: Option<&Path>) -> String {
    if text == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| text.to_string());
    }
    if let Some(rest) = text.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            // Bash reads `~//x` as `$HOME//x`, but joining `/x` to a path
            // here would leave only `/x`.
            return Path::new(&home)
                .join(rest.trim_start_matches('/'))
                .to_string_lossy()
                .into_owned();
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let text = text.replace("$HOME", &home).replace("${HOME}", &home);
    match cwd {
        Some(cwd) => {
            let pwd = cwd.to_string_lossy();
            text.replace("$PWD", pwd.as_ref())
                .replace("${PWD}", pwd.as_ref())
        }
        None => text,
    }
}

/// Whether the raw word starts with a tilde prefix Bash will expand: a leading
/// `~` and, up to the first `/`, no quote, backslash or expansion character.
fn unquoted_tilde_prefix(raw: &str) -> bool {
    let Some(after) = raw.strip_prefix('~') else {
        return false;
    };
    let prefix = &after[..after.find('/').unwrap_or(after.len())];
    !prefix.contains(['\'', '"', '\\', '$', '`'])
}

/// Bash expands a leading `~+` to `$PWD`, `~-` to `$OLDPWD`, `~N`, `~+N` and
/// `~-N` to directory-stack entries, and `~name` to that user's home before the
/// command sees the word. Plain `~` and `~/` are left for `home`. `None` means
/// the prefix names a directory the scanner cannot determine, so the caller
/// must not treat the word as a path in the project.
fn expand_tilde_prefix(text: &str) -> Option<String> {
    let Some(after) = text.strip_prefix('~') else {
        return Some(text.to_owned());
    };
    let (prefix, rest) = after.split_at(after.find('/').unwrap_or(after.len()));
    let base = match prefix {
        "" => return Some(text.to_owned()),
        _ if prefix
            .trim_start_matches(['+', '-'])
            .bytes()
            .all(|byte| byte.is_ascii_digit()) =>
        {
            // `~+` and `~-` read `PWD` and `OLDPWD`, which the command can set
            // to anything (`export PWD=/etc`), and the directory-stack forms
            // depend on earlier directory changes, including ones made before
            // this command line. None of them follows the scan's directory.
            return None;
        }
        name => user_home(name)?,
    };
    let mut expanded = base.into_os_string().into_string().ok()?;
    expanded.push_str(rest);
    Some(expanded)
}

/// The home directory the account database lists for `name`. Bash uses the
/// same lookup; a name it cannot find here may still resolve when the command
/// runs, so a failed lookup is unknown rather than a literal relative path.
#[cfg(unix)]
fn user_home(name: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name).ok()?;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 16384];
    // SAFETY: the passwd entry and byte buffer are writable for their declared
    // sizes; the entry is read only after getpwnam_r reports a match.
    let status = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }
    // SAFETY: a successful lookup initialized the entry, and pw_dir points into
    // the live buffer. The path is copied before the buffer is released.
    let path = unsafe {
        let entry = entry.assume_init();
        if entry.pw_dir.is_null() {
            return None;
        }
        PathBuf::from(std::ffi::OsStr::from_bytes(
            std::ffi::CStr::from_ptr(entry.pw_dir).to_bytes(),
        ))
    };
    path.is_absolute().then_some(path)
}

#[cfg(not(unix))]
fn user_home(_name: &str) -> Option<PathBuf> {
    None
}

/// The fixed part of a path pattern before its first wildcard, which every
/// match starts with (empty for a pattern that starts with one: its matches
/// lie in the working directory). `None` when a match may leave that part:
/// a `..` component after the wildcard (`sub/*/../..`), or a component with
/// a wildcard that can match `..` itself, as `.*` does before bash 5.2.
fn glob_prefix(text: &str) -> Option<&str> {
    let Some(index) = text.find(['?', '*', '[']) else {
        return Some(text);
    };
    let start = text[..index].rfind('/').map_or(0, |slash| slash + 1);
    let leaves = text[start..].split('/').any(|component| {
        component == ".."
            || (component.contains(['?', '*', '['])
                && super::glob_matches::matches_dot_dot(component))
    });
    (!leaves).then(|| &text[..index])
}

fn dynamic(text: &str) -> bool {
    text.starts_with('(')
        || text.contains("$(")
        || text.contains("${")
        || text.contains('`')
        || text.contains('$')
}

/// Where `path` leads, the way the kernel follows it: symlinks in the part
/// that exists are resolved before a later `..` applies, so `lnk/../w`
/// with `lnk -> ../other` is the `w` next to `other`. A part that doesn't
/// exist yet is appended as written.
fn resolve_existing(path: &Path) -> PathBuf {
    // A per-process folder would resolve to the scanner's own; keep such a
    // path as written (see `resolve_physical`).
    on_disk(path).unwrap_or_else(|| super::normalize_path(path))
}

/// [`resolve_existing`], or `None` for a path through `/proc/self/cwd` or
/// one of its kin (see `path_resolution::reaches_own_process`): the shell
/// that runs the command finds its own folders there, not the scanner's,
/// which resolving here would give.
fn on_disk(path: &Path) -> Option<PathBuf> {
    if super::path_resolution::reaches_own_process(path) {
        return None;
    }
    Some(
        std::fs::canonicalize(path)
            .map(aft_base::path_aliases::fold)
            .unwrap_or_else(|_| {
                let resolved = super::path_resolution::resolve(path, false);
                super::normalize_path(resolved.as_deref().unwrap_or(path))
            }),
    )
}

/// [`resolve_existing`]: `path` as the folders on disk lead now, without
/// the links the line itself creates.
pub(super) fn resolve_on_disk(path: &Path) -> PathBuf {
    let resolved = resolve_existing(path);
    scan_report::leads_to(path, &resolved);
    resolved
}

/// [`resolve_existing`] for a path the line uses, which also follows the
/// symlinks and hard links that commands earlier in the line create (see
/// `created_links`). `None` when it leads through one whose target the
/// scan can't tell, or through a per-process folder (see [`on_disk`]).
pub(super) fn resolve_physical(path: &Path) -> Option<PathBuf> {
    resolve_physical_using(path, on_disk).inspect(|resolved| scan_report::leads_to(path, resolved))
}

fn resolve_physical_using(
    path: &Path,
    resolve_on_disk: impl FnOnce(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if super::msys_path::readings_differ(path) {
        return None;
    }
    if capturing_omitted_targets() || escape_arguments::active() {
        // The check refuses such a name. Following it here would give a
        // place that may not be the file's.
        if let Some(name) = aft_base::path_aliases::unknown_place_on_the_way(path) {
            return Some(name);
        }
    }
    match super::created_links::resolve(path) {
        super::created_links::Resolved::Unaffected => resolve_on_disk(path),
        super::created_links::Resolved::Through(path) => Some(super::normalize_path(&path)),
        super::created_links::Resolved::Unknown => None,
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn push_bash_ask(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    patterns: Vec<String>,
    tokens: &[String],
) {
    let stable = arity::prefix(tokens).join(" ");
    if stable.is_empty() {
        return;
    }
    push_ask(
        asks,
        seen,
        PermissionAsk {
            kind: PermissionKind::Bash,
            patterns,
            always: vec![format!("{stable} *")],
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: Vec::new(),
        },
    );
}

/// Match POSIX device-file paths on the RAW string the agent typed (not a
/// canonicalized PathBuf — see the call site for why). `/dev/fd/` accepts
/// only bare numeric descriptors: `/dev/fd/../sda` resolves to a real block
/// device, and the scanner must fail closed on anything path-shaped.
fn is_device_file(s: &str) -> bool {
    matches!(
        s,
        "/dev/null"
            | "/dev/zero"
            | "/dev/random"
            | "/dev/urandom"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
            | "/dev/tty"
    ) || s
        .strip_prefix("/dev/fd/")
        .is_some_and(|fd| !fd.is_empty() && fd.bytes().all(|b| b.is_ascii_digit()))
}

fn redirect_operation(input_only: bool) -> AccessOperation {
    // Only a plain `<` input redirect reads its target; `>`, `>>`,
    // `&>`, `<>` and friends can create or truncate it.
    if input_only {
        AccessOperation::Read
    } else {
        AccessOperation::Write
    }
}

pub(super) fn push_external_path(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    project_root: &Path,
    path: &Path,
    operation: AccessOperation,
    read_exemption: Option<ReadExemption<'_>>,
) {
    push_scoped_external_path(
        asks,
        seen,
        project_root,
        path,
        operation,
        GrantKind::File,
        read_exemption,
    );
}

pub(super) fn capturing_omitted_targets() -> bool {
    OMITTED_TARGETS.with_borrow(Option::is_some)
}

pub(super) fn record_omitted_target(path: &Path, operation: AccessOperation, kind: GrantKind) {
    OMITTED_TARGETS.with_borrow_mut(|targets| {
        if let Some(targets) = targets {
            targets.omitted.push(AccessGrant {
                path: path.to_path_buf(),
                operation,
                kind,
            });
        }
    });
}

/// Record a tree of which a command prints only names and sizes.
fn record_listed_tree(path: &Path) {
    OMITTED_TARGETS.with_borrow_mut(|targets| {
        if let Some(targets) = targets {
            targets.listed.push(AccessGrant {
                path: path.to_path_buf(),
                operation: AccessOperation::Read,
                kind: GrantKind::Subtree,
            });
        }
    });
}

#[cfg(unix)]
fn record_matched(matched: Vec<PathBuf>) {
    OMITTED_TARGETS.with_borrow_mut(|targets| {
        if let Some(targets) = targets {
            targets.matched.extend(matched);
        }
    });
}

fn push_scoped_external_path(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    project_root: &Path,
    path: &Path,
    operation: AccessOperation,
    kind: GrantKind,
    read_exemption: Option<ReadExemption<'_>>,
) {
    if capturing_omitted_targets()
        && (kind == GrantKind::Subtree || omitted_from_external_asks(project_root, path))
    {
        record_omitted_target(path, operation, kind);
    }
    scan_report::place(path, operation, kind);
    let Some(grant) = external_target(project_root, path, operation, read_exemption) else {
        return;
    };
    let scope = crate::access_policy::directory_scope(&grant);
    push_external_grant(asks, seen, &scope, grant);
}

/// Asks for `grant`, shown to the user as `scope`.
fn push_external_grant(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    scope: &AccessGrant,
    grant: AccessGrant,
) {
    let pattern = scope_pattern(scope);
    push_ask(
        asks,
        seen,
        PermissionAsk {
            kind: PermissionKind::ExternalDirectory,
            patterns: vec![pattern.clone()],
            always: vec![pattern],
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: vec![grant],
        },
    );
}

/// The pattern of the ask for `grant`. As in [`ProcessPath::push`], a place in
/// a process folder is shown as it is.
fn external_pattern(grant: &AccessGrant) -> String {
    if ProcessPath::granted(grant).is_some() {
        return scope_pattern(grant);
    }
    scope_pattern(&crate::access_policy::directory_scope(grant))
}

fn scope_pattern(scope: &AccessGrant) -> String {
    match scope.kind {
        GrantKind::File => display_path(&scope.path),
        GrantKind::Subtree => format!("{}/*", display_path(&scope.path)),
    }
}

fn external_target(
    project_root: &Path,
    path: &Path,
    operation: AccessOperation,
    read_exemption: Option<ReadExemption<'_>>,
) -> Option<AccessGrant> {
    if omitted_from_external_asks(project_root, path) {
        return None;
    }
    if operation == AccessOperation::Read && read_exemption.is_some_and(|is_exempt| is_exempt(path))
    {
        return None;
    }
    Some(AccessGrant {
        path: path.to_path_buf(),
        kind: if path.is_dir() {
            GrantKind::Subtree
        } else {
            GrantKind::File
        },
        operation,
    })
}

fn omitted_from_external_asks(project_root: &Path, path: &Path) -> bool {
    within(path, project_root) || super::is_system_temp_path(path)
}

/// Whether `path` lies in `root`. A `cd` keeps the logical spelling bash
/// gives `$PWD`, so on Windows a path built from it may lack the `\\?\`
/// prefix that a canonical project folder has; compare both without it.
pub(super) fn within(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::windows_path::normalize_windows_path(path)
            .starts_with(crate::windows_path::normalize_windows_path(root))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

pub(super) fn push_ask(
    asks: &mut Vec<PermissionAsk>,
    seen: &mut HashSet<String>,
    mut ask: PermissionAsk,
) {
    ask.keep_process_folders_unsaved();
    if seen.insert(format!(
        "{:?}:{:?}:{:?}",
        ask.kind, ask.patterns, ask.always
    )) {
        asks.push(ask);
    } else if let Some(existing) = asks.iter_mut().find(|existing| {
        existing.kind == ask.kind
            && existing.patterns == ask.patterns
            && existing.always == ask.always
    }) {
        if ask.unreadable {
            existing.directories = if existing.unreadable {
                Directories::both(existing.directories.take(), ask.directories)
            } else {
                ask.directories
            };
        }
        existing.unreadable |= ask.unreadable;
        existing.copy_budget_only &= ask.copy_budget_only;
        // A single displayed folder ask may represent several files. Keep all
        // of them so approving one file cannot authorize its unapproved sibling.
        for target in ask.targets {
            if let Some(prior) = existing
                .targets
                .iter_mut()
                .find(|prior| same_external_target(prior, &target))
            {
                if target.operation == AccessOperation::Write {
                    prior.operation = AccessOperation::Write;
                }
            } else {
                existing.targets.push(target);
            }
        }
    }
}

fn same_external_target(
    left: &crate::access_policy::AccessGrant,
    right: &crate::access_policy::AccessGrant,
) -> bool {
    #[cfg(windows)]
    let same_path = crate::windows_path::normalize_windows_path(&left.path)
        == crate::windows_path::normalize_windows_path(&right.path);
    #[cfg(not(windows))]
    let same_path = left.path == right.path;
    same_path && left.kind == right.kind
}

#[cfg(test)]
mod tests {
    struct ScannerFixture(std::sync::Arc<crate::config::Config>);

    impl crate::pinned_config::PinnedConfig for ScannerFixture {
        fn config(&self) -> std::sync::Arc<crate::config::Config> {
            self.0.clone()
        }
    }

    impl crate::bash_background::TaskRegistryAccess for ScannerFixture {
        fn bash_background(&self) -> &crate::bash_background::BgTaskRegistry {
            panic!("these scanner cases do not inspect task artifacts")
        }
    }

    impl super::PermissionScanHost for ScannerFixture {}
    use super::*;

    #[test]
    fn mxc_permission_scan_matches_launch_with_old_git_and_pwsh() {
        use crate::{bash_background::BashShell, windows_shell::mxc};

        let _host = mxc::test_host::with_old_git_and_pwsh();
        let launch = mxc::shell_for_launch(BashShell::Bash).unwrap();
        assert_eq!(launch.binary(), "pwsh.exe");
        assert_eq!(
            with_launch_shell(true, |syntax| syntax),
            windows_launch_syntax(&[launch])
        );
        assert_eq!(
            with_launch_shell(false, |syntax| syntax),
            Some(LaunchSyntax::Posix(ShellSyntax::Bash))
        );
    }

    #[test]
    fn mxc_escape_argument_capture_keeps_ordinary_powershell_asks() {
        let _host = crate::windows_shell::mxc::test_host::with_old_git_and_pwsh();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let notes = root.join("notes.txt");
        std::fs::write(&notes, "fixture").unwrap();
        let scan = || {
            with_launch_shell(true, |syntax| {
                scan_in_launch_shell(
                    "gc notes.txt",
                    &root,
                    &root,
                    None,
                    syntax,
                    ExecutableNames::HOST,
                    None,
                    false,
                )
            })
        };
        let (asks, targets) = capture_escape_argument_targets(scan);
        assert!(asks.iter().any(|ask| ask
            .always
            .iter()
            .any(|pattern| pattern.eq_ignore_ascii_case("get-content *"))));
        assert!(targets.iter().any(|target| target.path == notes));
    }

    #[test]
    fn powershell_escape_collects_native_attached_short_option_values() {
        use crate::bash_permissions::path_resolution::same_path;

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        let denied = root.join("private/key");
        let allowed = root.join("patterns.txt");
        for path in [&denied, &allowed] {
            std::fs::write(path, "fixture").unwrap();
        }
        for (command, expected) in [
            ("rg -fprivate/key README.md", &denied),
            ("rg -ofprivate/key README.md", &denied),
            ("rg -fpatterns.txt README.md", &allowed),
        ] {
            let (_, targets) = capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root));
            });
            assert!(
                targets
                    .iter()
                    .any(|target| same_path(&target.path, expected)),
                "{command}: {targets:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_escape_collects_absolute_and_relative_literal_arguments() {
        use crate::windows_path::normalize_windows_path;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let project = tempfile::tempdir().unwrap();
        let root = normalize_windows_path(&project.path().canonicalize().unwrap());
        let denied = root.join("Private").join("protected fixture.txt");
        std::fs::create_dir(denied.parent().unwrap()).unwrap();
        std::fs::write(&denied, "fixture").unwrap();
        let mut paths = vec![
            denied.to_str().unwrap().to_lowercase(),
            r"private\PROTECTED FIXTURE.txt".into(),
        ];
        let input: Vec<u16> = denied.as_os_str().encode_wide().chain(Some(0)).collect();
        let size = unsafe { GetShortPathNameW(input.as_ptr(), std::ptr::null_mut(), 0) };
        assert_ne!(size, 0, "{}", std::io::Error::last_os_error());
        let mut output = vec![0; size as usize];
        let written = unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), size) };
        assert!(written > 0 && written < size);
        let alias = std::ffi::OsString::from_wide(&output[..written as usize]);
        let alias = alias.into_string().unwrap();
        if alias.eq_ignore_ascii_case(denied.to_str().unwrap()) {
            assert!(std::env::var_os("AFT_TEST_REQUIRE_WINDOWS_SHORT_PATH").is_none());
            eprintln!("skipped 8.3 spelling: the temp volume did not provide an alias");
        } else {
            paths.push(alias);
        }
        for path in paths {
            let (_, bash_targets) = capture_escape_argument_targets(|| {
                scan_in_launch_shell(
                    &format!(r#""$PROGRAM" '{path}'"#),
                    &root,
                    &root,
                    None,
                    Some(LaunchSyntax::Posix(ShellSyntax::Bash)),
                    ExecutableNames::WINDOWS,
                    None,
                    false,
                )
            });
            let (_, pwsh_targets) = capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(
                    &format!("& $env:PROGRAM '{path}'"),
                    &root,
                    Some(&root),
                );
            });
            for targets in [&bash_targets, &pwsh_targets] {
                assert!(
                    targets.iter().any(|target| {
                        crate::bash_permissions::path_resolution::same_path(
                            &normalize_windows_path(&target.path),
                            &denied,
                        )
                    }),
                    "{path}: {targets:?}"
                );
            }
        }
    }

    fn directory_paths(command: &str, cwd: &Path) -> Vec<PathBuf> {
        top_level_directory_targets(command, cwd, &|_| false)
            .into_iter()
            .map(|target| target.path)
            .collect()
    }

    fn external_ask_shapes(command: &str, project: &Path) -> Vec<(Vec<String>, Vec<String>)> {
        scan_with_project_root(command, project, project)
            .into_iter()
            .filter(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory))
            .map(|ask| (ask.patterns, ask.always))
            .collect()
    }

    #[test]
    fn executable_case_marks_non_ascii_heads_unreadable_on_case_insensitive_hosts() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for command in [
            "\u{17f}h -c 'git push'",
            "ba\u{17f}h -c 'git push'",
            "ma\u{212a}e --eval=x x",
        ] {
            let asks = scan_with_read_exemption(command, root, root, None, true);
            assert_eq!(asks.len(), 1, "{command}");
            assert!(asks[0].unreadable, "{command}");
            let asks = scan_with_read_exemption(command, root, root, None, false);
            assert!(asks.iter().all(|ask| !ask.unreadable), "{command}");
        }
        // Readable commands on the same line keep their asks, so a deny rule
        // such as `git push*` still applies to them.
        let asks = scan_with_read_exemption("git push --force; \u{e9}", root, root, None, true);
        assert!(asks.iter().any(|ask| ask.unreadable));
        assert!(asks.iter().any(|ask| ask
            .patterns
            .iter()
            .any(|pattern| pattern == "git push --force")));
        // Its redirects are still checked, so a folder rule applies to them.
        let asks =
            scan_with_read_exemption("\u{e9} > /etc/aft-case-fold-probe", root, root, None, true);
        assert!(asks.iter().any(|ask| ask.unreadable));
        assert!(asks
            .iter()
            .any(|ask| ask.kind == PermissionKind::ExternalDirectory));
    }

    #[test]
    fn executable_case_checks_file_command_targets_on_case_insensitive_hosts() {
        let project = tempfile::tempdir().unwrap();
        // The system temp folder is exempt from these asks, so aim outside it.
        let command = "Touch /etc/aft-case-fold-probe";
        let external = |fold| {
            scan_with_read_exemption(command, project.path(), project.path(), None, fold)
                .iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory)
        };
        assert!(external(true));
        assert!(!external(false));
    }

    #[test]
    fn executable_case_checks_both_spellings_against_host_denies() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for fold in [true, false] {
            let asks = scan_with_read_exemption("Git push --force", root, root, None, fold);
            assert_eq!(asks.len(), 1);
            let patterns = &asks[0].patterns;
            let matches_prefix =
                |prefix| patterns.iter().any(|pattern| pattern.starts_with(prefix));
            assert_eq!(matches_prefix("git push"), fold, "deny `git push*`");
            assert!(matches_prefix("Git push"), "deny `Git push*`");
            assert_eq!(
                patterns[0],
                if fold {
                    "git push --force"
                } else {
                    "Git push --force"
                }
            );
            assert_eq!(patterns.len(), if fold { 2 } else { 1 });
        }
    }

    #[test]
    fn executable_case_preserves_the_path_prefix_and_rest_of_the_line() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let command = "CI=UP ./Tools/Git  show Git";
        let asks = scan_with_read_exemption(command, root, root, None, true);
        let patterns = &asks[0].patterns;
        assert!(patterns
            .iter()
            .any(|pattern| pattern == "CI=UP ./Tools/git  show Git"));
        assert!(patterns.iter().any(|pattern| pattern == command));
    }

    #[test]
    fn executable_case_checks_the_xargs_target_on_case_insensitive_hosts() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let command = "XARGS Git status --";
        let asks = scan_with_read_exemption(command, root, root, None, true);
        assert_eq!(asks.len(), 2);
        assert_eq!(asks[0].patterns, ["xargs Git status --", command]);
        assert_eq!(asks[1].patterns, ["git status --", "Git status --"]);
        let asks = scan_with_read_exemption(command, root, root, None, false);
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].patterns, [command]);
    }

    #[test]
    fn executable_case_uses_builtin_wrapper_models_after_folding() {
        let root = Path::new(".");
        let scan = |command| scan_with_read_exemption(command, root, root, None, true);
        for line in ["Command echo hello", "/usr/bin/COMMAND echo hello"] {
            assert!(scan(line).iter().any(|ask| ask.patterns == ["echo hello"]));
        }
        for line in ["Jobs -x :", "/usr/bin/FC -s"] {
            assert!(scan(line).iter().any(|ask| ask.unreadable));
        }
    }

    #[test]
    fn directory_targets_preserve_literal_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let absolute = dir.path().canonicalize().unwrap();
        let command = format!("cd '{}' && cd nested && cd '~/literal'", absolute.display());
        let targets = top_level_directory_targets(&command, &absolute, &|_| false);
        assert_eq!(
            targets
                .iter()
                .map(|target| target.literal_absolute)
                .collect::<Vec<_>>(),
            [true, false, false]
        );
    }

    #[test]
    fn directory_targets_background_lists_preserve_foreground() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let cases = [
            (
                "cd nested & cd child & cd ..",
                vec![
                    cwd.join("nested"),
                    cwd.join("child"),
                    cwd.parent().unwrap().to_path_buf(),
                ],
            ),
            (
                "false && cd nested & cd ..",
                vec![cwd.parent().unwrap().to_path_buf()],
            ),
            ("sleep 1 & false && cd ..", vec![]),
            (
                "cd nested && { sleep 1 & cd ..; }",
                vec![cwd.join("nested"), cwd.clone()],
            ),
            ("sleep 1 & cd ..", vec![cwd.parent().unwrap().to_path_buf()]),
            (
                "cd nested & cd ..",
                vec![cwd.join("nested"), cwd.parent().unwrap().to_path_buf()],
            ),
            (
                "cd nested && sleep 1 & cd ..",
                vec![cwd.join("nested"), cwd.parent().unwrap().to_path_buf()],
            ),
            (
                "cd nested; sleep 1 & cd ..",
                vec![
                    cwd.join("nested"),
                    cwd.clone(),
                    cwd.parent().unwrap().to_path_buf(),
                ],
            ),
        ];
        for (command, expected) in cases {
            assert_eq!(directory_paths(command, &cwd), expected, "{command}");
        }
    }

    #[test]
    fn directory_targets_preserve_success_and_failure_reachability() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let parent = cwd.parent().unwrap().to_path_buf();
        assert_eq!(
            directory_paths("false && cd nested; cd ..", &cwd),
            vec![parent.clone()]
        );
        assert_eq!(
            directory_paths("true || cd nested; cd ..", &cwd),
            vec![parent.clone()]
        );
        assert_eq!(
            directory_paths("maybe && cd nested; cd ..", &cwd),
            vec![cwd.join("nested")]
        );
        assert_eq!(
            directory_paths("cd nested || cd fallback", &cwd),
            vec![cwd.join("nested"), cwd.join("fallback")]
        );
        assert_eq!(
            directory_paths("! cd nested && cd ..", &cwd),
            vec![cwd.join("nested"), parent.clone()]
        );
        assert!(directory_paths("false && cd ../not-executed", &cwd).is_empty());
        assert!(directory_paths("true || cd ../not-executed", &cwd).is_empty());
        assert_eq!(
            directory_paths("true >/not-writable && cd nested; cd ..", &cwd),
            vec![cwd.join("nested")]
        );
    }

    #[test]
    fn directory_targets_only_drop_failures_for_known_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir(cwd.join("a")).unwrap();
        std::fs::create_dir(cwd.join("b")).unwrap();
        let known_directory = |path: &Path| path.starts_with(&cwd) && path.is_dir();
        for (command, expected) in [
            ("cd a; cd ../b", vec![cwd.join("a"), cwd.join("b")]),
            ("maybe && cd a; cd ../b", vec![cwd.join("a")]),
            (
                "cd missing; cd ../b",
                vec![
                    cwd.join("missing"),
                    cwd.join("b"),
                    cwd.parent().unwrap().join("b"),
                ],
            ),
            ("cd a || cd ..", vec![cwd.join("a")]),
            ("set -eo pipefail; cd a || cd ..", vec![cwd.join("a")]),
            (
                "set -o physical; cd a || cd ..",
                vec![cwd.join("a"), cwd.parent().unwrap().to_path_buf()],
            ),
            (
                "cd a >/not-writable || cd ..",
                vec![cwd.join("a"), cwd.parent().unwrap().to_path_buf()],
            ),
        ] {
            let paths: Vec<_> = top_level_directory_targets(command, &cwd, &known_directory)
                .into_iter()
                .map(|target| target.path)
                .collect();
            assert_eq!(paths, expected, "{command}");
        }
    }

    #[test]
    fn directory_targets_keep_main_shell_outside_redirected_pipeline_stages() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir(cwd.join("a")).unwrap();
        let parent = cwd.parent().unwrap().to_path_buf();
        for (command, expected) in [
            ("cd a && x 2>&1 | b && cd ..", cwd.clone()),
            ("cd a && x 2>&1 | b || cd ..", cwd.clone()),
            ("cd a && x 2>&1 | b; cd ..", cwd.clone()),
            ("cd a 2>&1 | b && cd ..", parent.clone()),
            ("cd a 2>&1 | b; cd ..", parent),
        ] {
            let paths: Vec<_> = top_level_directory_targets(command, &cwd, &|p| p == cwd.join("a"))
                .into_iter()
                .map(|target| target.path)
                .collect();
            assert_eq!(paths, [cwd.join("a"), expected], "{command}");
        }
    }

    #[test]
    fn directory_targets_keep_cwd_only_for_loops_without_directory_effects() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let targets = |command| {
            top_level_directory_targets(command, &cwd, &|path| path == cwd.join("a"))
                .into_iter()
                .map(|target| target.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            targets(
                "cd a && for c in first second; do bash run.sh \"$c\" >/dev/null; done && cd .."
            ),
            [cwd.join("a"), cwd.clone()]
        );
        assert_eq!(
            targets("cd a && for c in first second; do cd ../b; done && cd .."),
            [cwd.join("a")]
        );
    }

    #[test]
    fn directory_targets_only_prove_supported_cd_invocations() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for name in ["a", "-Z"] {
            std::fs::create_dir(cwd.join(name)).unwrap();
        }
        for (command, destination) in [
            ("cd a || cd ..", "a"),
            ("cd -e a || cd ..", "a"),
            ("cd -@ a || cd ..", "a"),
            ("cd '-LP' -e@ -- a || cd ..", "a"),
            ("cd -- -Z || cd ..", "-Z"),
        ] {
            let targets = top_level_directory_targets(command, &cwd, &|path| path.is_dir());
            assert_eq!(targets.len(), 1, "{command}");
            assert_eq!(targets[0].path, cwd.join(destination), "{command}");
        }
        for command in [
            "cd a extra || cd ..",
            "cd -Z a || cd ..",
            "cd -PZ a || cd ..",
            "cd -- a extra || cd ..",
        ] {
            let targets = top_level_directory_targets(command, &cwd, &|path| path.is_dir());
            assert_eq!(targets.len(), 1, "{command}");
            assert_eq!(targets[0].path, cwd.parent().unwrap(), "{command}");
        }
    }

    #[test]
    fn directory_targets_bound_reachable_cwd_alternatives() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let command = format!(
            "cd a; cd b; cd c; cd d; cd ..; cd '{}' && cd child",
            cwd.display()
        );
        let targets = directory_paths(&command, &cwd);
        assert_eq!(targets.len(), 17);
        assert_eq!(&targets[15..], &[cwd.clone(), cwd.join("child")]);
    }

    #[test]
    fn directory_targets_follow_successive_literal_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            directory_paths("cd nested && cd ..", &cwd),
            vec![cwd.join("nested"), cwd.clone()]
        );
        assert_eq!(
            directory_paths("pushd nested && cd ../..", &cwd),
            vec![cwd.join("nested"), cwd.parent().unwrap().to_path_buf()]
        );
        assert_eq!(
            directory_paths("pushd -- nested && cd ../..", &cwd),
            vec![cwd.join("nested"), cwd.parent().unwrap().to_path_buf()]
        );
    }

    #[test]
    fn directory_targets_stop_resolving_relative_paths_after_unknown_changes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for prefix in [
            "cd \"$X\"",
            "cd $X",
            "cd ${X}",
            "pushd \"$X\"",
            "cd -",
            "pushd +1",
            "popd",
            "cd",
            "cd ~another_user",
            "cd ~/nested/*",
            "cd ../*",
        ] {
            let command = format!("{prefix} && cd ..; cd '{}' && cd nested", cwd.display());
            assert_eq!(
                directory_paths(&command, &cwd),
                vec![cwd.clone(), cwd.join("nested")],
                "{prefix}"
            );
        }
    }

    #[test]
    fn directory_targets_unfollowable_pushd_forgets_successful_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for change in [
            "pushd +1",
            "pushd -1",
            "pushd -- -1",
            "pushd",
            "pushd -n /usr",
            "pushd -1 ignored",
            "pushd /usr extra",
            "pushd \"$UNKNOWN\"",
        ] {
            for separator in [";", "&&"] {
                let command = format!("{change} {separator} cd child");
                assert!(directory_paths(&command, &cwd).is_empty(), "{command}");
            }
            // A failed pushd leaves the cwd unchanged; a background pushd must
            // not change the foreground shell's cwd.
            for command in [
                format!("{change} || cd child"),
                format!("{change} & cd child"),
            ] {
                assert_eq!(
                    directory_paths(&command, &cwd),
                    vec![cwd.join("child")],
                    "{command}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_targets_stack_unknown_preserves_physical_mode_and_absolute_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("deep");
        std::fs::create_dir(&deep).unwrap();
        std::os::unix::fs::symlink("..", deep.join("link")).unwrap();
        for (option, last) in [
            ("-P", root.parent().unwrap().to_path_buf()),
            ("-o physical", root.parent().unwrap().to_path_buf()),
            ("+P", deep.clone()),
            ("+o physical", deep.clone()),
        ] {
            let command = format!(
                "set {option}; pushd -1 ignored; cd '{}' && cd link && cd ..",
                deep.display()
            );
            assert_eq!(
                directory_paths(&command, &deep),
                vec![deep.clone(), root.clone(), last],
                "{command}"
            );
        }
    }

    #[test]
    fn quoted_heredoc_body_is_not_scanned_as_commands_or_paths() {
        let scratch = std::env::current_dir().unwrap().join("target/bash-heredoc");
        std::fs::create_dir_all(&scratch).unwrap();
        let fixture = tempfile::tempdir_in(scratch).unwrap();
        let project = fixture.path().join("project");
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(project.join("gate.sh"), "").unwrap();
        let command = format!(
            "cat > '{}/gate.sh' <<'EOF'\ncp '{}/body-only.txt' /tmp/copy\nsed -n '1p' '{}/body-only.txt'\npython3 - <<'PY'\nprint('$(body_only_command /tmp/data)')\nPY\necho \"$HOME $(body_only_command '{}/body-only.txt')\"\nEOF\n",
            project.display(), outside.display(), outside.display(), outside.display(),
        );
        let asks = scan_with_project_root(&command, &project, &outside);
        assert_eq!(
            asks.len(),
            2,
            "only the working directory and outer cat command may ask: {asks:?}"
        );
        assert_eq!(
            asks[0].targets,
            [AccessGrant {
                path: outside.canonicalize().unwrap(),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Read,
            }]
        );
        assert_eq!(asks[1].kind, PermissionKind::Bash);
        assert_eq!(asks[1].always, ["cat *"]);
        assert!(asks[1].patterns[0].starts_with("cat > "));
    }

    #[test]
    fn unknown_cwd_preserves_individual_command_permissions() {
        let project = tempfile::tempdir().unwrap();
        let command = "cd \"$DEST\" && rm -rf build";
        let asks = scan_with_project_root(command, project.path(), project.path());
        let rm = asks
            .iter()
            .find(|ask| ask.patterns == ["rm -rf build"])
            .expect("the host must still evaluate rm command rules");
        assert_eq!(rm.kind, PermissionKind::Bash);
        assert_eq!(rm.always, ["rm *"]);
        assert!(rm.reason.is_none());
        let exact = asks
            .iter()
            .find(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
            .expect("the unknown directory still needs exact-command approval");
        assert_eq!(exact.kind, PermissionKind::Bash);
        assert_eq!(exact.patterns, [command]);
        assert!(exact.always.is_empty());
        assert!(asks
            .iter()
            .all(|ask| ask.kind != PermissionKind::ExternalDirectory));
    }

    #[test]
    fn relative_paths_after_an_unknown_directory_change_ask() {
        let project = tempfile::tempdir().unwrap();
        for command in [
            "cd \"$TARGET\" && rm -rf build",
            "cd - && rm notes.txt",
            // A function body may run with directories its caller pushed.
            "f() { popd && rm notes.txt; }; f",
            "pushd +1 && rm notes.txt",
            "pushd && rm notes.txt",
            "cd \"$TARGET\" && cd sub && rm notes.txt",
            "cd \"$TARGET\" && echo hi > out.txt",
            "cd \"$TARGET\"; cat 'quoted name'/file",
        ] {
            assert_unknown_cwd_ask(command, project.path());
        }
    }

    fn assert_unknown_cwd_ask(command: &str, project: &Path) {
        let asks = scan_with_project_root(command, project, project);
        let exact = asks
            .iter()
            .find(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
            .unwrap();
        assert_eq!(exact.patterns, [command], "{command}");
        assert!(exact.always.is_empty(), "{command}");
        assert_eq!(exact.reason.as_deref(), Some(UNKNOWN_CWD_PERMISSION_REASON));
        assert!(asks.iter().all(|ask| ask.kind != PermissionKind::ExternalDirectory || !ask.targets.is_empty()), "{asks:?}");
    }

    #[cfg(unix)]
    #[test]
    fn rotated_directory_stack_cannot_restore_a_stale_project_directory() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("+1")).unwrap();
        std::fs::create_dir(project.path().join("-1")).unwrap();
        let project_path = project.path().display();
        for change in [
            "pushd +1",
            "pushd -1",
            "pushd '+1'",
            "pushd '-1'",
            "pushd",
            "pushd /usr extra",
            "pushd missing-directory",
            "pushd \"$UNKNOWN\"",
            "popd +1",
            "popd -1",
            "popd -n",
        ] {
            let command = format!(
                "pushd /usr; pushd /etc; pushd '{project_path}'; {change}; popd; rm notes.txt"
            );
            assert_unknown_cwd_ask(&command, project.path());
        }
    }

    #[test]
    fn numeric_directory_stack_options_are_preserved() {
        let command = "popd -1";
        let tree = parse_tree(command).unwrap();
        let mut commands = Vec::new();
        collect_commands(tree.root_node(), &mut commands);
        assert_eq!(commands.len(), 1);
        let parts = command_parts(command, commands[0]);
        assert_eq!(
            parts
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>(),
            ["popd", "-1"]
        );
    }

    #[test]
    fn directory_targets_preserve_conditional_cwd_alternatives() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            directory_paths("cd nested || printf fallback; cd ..", &cwd),
            vec![
                cwd.join("nested"),
                cwd.clone(),
                cwd.parent().unwrap().to_path_buf()
            ]
        );
        for command in [
            "if true; then cd nested; fi; cd ..",
            "while false; do cd nested; done; cd ..",
        ] {
            assert!(directory_paths(command, &cwd).is_empty(), "{command}");
        }
        let command = format!("if false; then cd '{}'; fi; cd ..", cwd.display());
        assert_eq!(directory_paths(&command, &cwd), vec![cwd]);
    }

    #[test]
    fn top_level_directory_targets_resolve_lists_and_options_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let targets = directory_paths(
            "cd -- nested && printf ok; pushd '../sibling repo'; cd ./other/..",
            &cwd,
        );
        assert_eq!(
            targets,
            vec![
                cwd.join("nested"),
                cwd.join("sibling repo"),
                cwd.parent().unwrap().join("sibling repo"),
            ]
        );
    }

    #[test]
    fn top_level_directory_targets_ignore_dynamic_and_deferred_commands() {
        let dir = tempfile::tempdir().unwrap();
        for command in [
            "cd $OTHER_CHECKOUT",
            "cd \"${OTHER_CHECKOUT}\"",
            "cd $(printf /outside)",
            "cd -",
            "pushd +1",
            "cd ../*",
            "f() { cd /outside; }; printf defined",
        ] {
            assert!(directory_paths(command, dir.path()).is_empty(), "{command}");
        }
    }

    #[test]
    fn directory_targets_child_shell_scopes_keep_outer_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let expected = vec![
            cwd.join("sub"),
            cwd.join("child"),
            cwd.parent().unwrap().join("outside"),
        ];
        for command in [
            "(cd sub && cd ../child); cd ../outside",
            "cd sub | cd child; cd ../outside",
            "printf '%s' \"$(cd sub && cd ../child)\"; cd ../outside",
            "printf '%s' \"$(cd sub)\" \"$(cd child)\"; cd ../outside",
            "cat <(cd sub && cd ../child); cd ../outside",
            "cd sub && cd ../child & cd ../outside",
        ] {
            assert_eq!(directory_paths(command, &cwd), expected, "{command}");
        }
    }

    #[test]
    fn directory_targets_uncertain_sequence_joins_forget_relative_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for separator in [";", "\n"] {
            let command = format!(
                "printf setup; cd a && bun test{separator} cd ../b; cd '{}' && cd child",
                cwd.display()
            );
            assert_eq!(
                directory_paths(&command, &cwd),
                vec![cwd.join("a"), cwd.clone(), cwd.join("child")],
                "{command}"
            );
        }
        assert_eq!(
            directory_paths("cd a && cd ../b", &cwd),
            vec![cwd.join("a"), cwd.join("b")]
        );
    }

    #[test]
    fn top_level_directory_targets_keep_quoted_tilde_literal() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        assert_eq!(
            directory_paths("cd '~/nested'", &cwd),
            vec![cwd.join("~/nested")]
        );
        assert_eq!(
            directory_paths(r"cd \~/nested", &cwd),
            vec![cwd.join("~/nested")]
        );
        assert_eq!(
            directory_paths(
                "cd ../sibling\\ repo; cd '../literal*'; cd '../$literal'",
                &cwd
            ),
            vec![
                cwd.parent().unwrap().join("sibling repo"),
                cwd.parent().unwrap().join("literal*"),
                cwd.parent().unwrap().join("$literal")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_targets_expand_inherited_home_until_the_shell_changes_it() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let home = std::env::home_dir().unwrap().canonicalize().unwrap();
        assert_eq!(directory_paths("cd ~", &cwd), [home.clone()]);
        for command in [
            "cd ~/fresh",
            "cd \"$UNKNOWN\"; cd ~/fresh",
            "pushd ~//fresh",
            "export HOME; cd ~/fresh",
            "unset OPENCODE_DB; cd ~/fresh",
            "false && export HOME=/elsewhere; cd ~/fresh",
            "(unset HOME); cd ~/fresh",
            "echo \"$(export HOME=/elsewhere)\"; cd ~/fresh",
            "export HOME=/elsewhere | true; cd ~/fresh",
            "export HOME=/elsewhere & cd ~/fresh",
        ] {
            assert_eq!(
                directory_paths(command, &cwd),
                [home.join("fresh")],
                "{command}"
            );
        }
        for command in [
            "export HOME=$(mktemp -d); cd ~/fresh",
            "HOME=/elsewhere; cd ~/fresh",
            "HOME=/elsewhere true; cd ~/fresh",
            "unset HOME; cd ~/fresh",
            "unknown && export HOME=/elsewhere; cd ~/fresh",
            "for c in first; do HOME=/elsewhere true; done; cd ~/fresh",
            "for HOME in /elsewhere; do true; done; cd ~/fresh",
        ] {
            assert!(directory_paths(command, &cwd).is_empty(), "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_targets_track_shell_physical_mode_and_async_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("deep");
        std::fs::create_dir(&deep).unwrap();
        std::os::unix::fs::symlink("..", deep.join("link")).unwrap();
        let parent = root.parent().unwrap().to_path_buf();
        for (command, expected) in [
            (
                "set -P; cd link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -o physical; cd link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -P; set +P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -o physical; set +o physical; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -P; cd -L link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -P; cd -L link && cd -L ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -- -P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set value -P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -eP; cd link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -P +P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "false && set -P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "true || set -P; cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -P; false || cd link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -P & cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            (
                "set -P; set +P & cd link && cd ..",
                vec![root.clone(), parent.clone()],
            ),
            (
                "set -P && : & cd link && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            ("cd link && : & cd ..", vec![root.clone(), root.clone()]),
            ("set -o; cd link && cd ..", vec![root.clone(), deep.clone()]),
        ] {
            let output = std::process::Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    &format!("{command} && pwd -P; code=$?; wait; exit \"$code\""),
                ])
                .current_dir(&deep)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(output.status.success(), "{command}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .last()
                    .unwrap()
                    .trim(),
                expected.last().unwrap().to_str().unwrap(),
                "{command}"
            );
            assert_eq!(directory_paths(command, &deep), expected, "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_targets_unknown_set_preserves_folder_but_not_mode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("deep");
        std::fs::create_dir(&deep).unwrap();
        std::os::unix::fs::symlink("..", deep.join("link")).unwrap();
        for prefix in [
            "source ./script",
            "eval \"$X\"",
            "set \"$OPTS\"",
            "set -o \"$OPT\"",
            "set -o unsupported",
            "set -P \"$OPTS\"",
        ] {
            let expected = if prefix.starts_with("set ") {
                vec![root.clone()]
            } else {
                vec![]
            };
            assert_eq!(
                directory_paths(&format!("{prefix}; cd link && cd .."), &deep),
                expected,
                "{prefix}"
            );
            let logical = format!(
                "{prefix}; set +P; cd '{}' && cd link && cd ..",
                deep.display()
            );
            assert_eq!(
                directory_paths(&logical, &deep),
                vec![deep.clone(), root.clone(), deep.clone()],
                "{prefix}"
            );
            let physical = format!(
                "{prefix}; set -P; cd '{}' && cd link && cd ..",
                deep.display()
            );
            assert_eq!(
                directory_paths(&physical, &deep),
                vec![
                    deep.clone(),
                    root.clone(),
                    root.parent().unwrap().to_path_buf()
                ],
                "{prefix}"
            );
        }
        assert_eq!(
            directory_paths("set \"$OPTS\"; cd .. && cd ..", &deep),
            vec![root.clone(), root.parent().unwrap().to_path_buf()]
        );
        let paired =
            top_level_directory_targets("set \"$OPTS\"; cd link/.. && cd ../..", &deep, &|_| false);
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].path, deep);
        assert_eq!(
            paired[0].alternate_path,
            Some(root.parent().unwrap().to_path_buf())
        );
        let explicit =
            top_level_directory_targets("set \"$OPTS\"; cd -P link/..", &deep, &|_| false);
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].path, root.parent().unwrap());
        assert_eq!(explicit[0].alternate_path, None);
        for both_known in [false, true] {
            let targets = top_level_directory_targets(
                "set \"$OPTS\"; cd link/.. || cd fallback",
                &deep,
                &|path| both_known || path.starts_with(&root),
            );
            assert_eq!(targets.len(), 2);
            assert_eq!(targets[1].path, deep.join("fallback"));
        }
        for command in ["set -- \"$X\"; cd ..", "set value \"$X\"; cd .."] {
            assert_eq!(
                directory_paths(command, &deep),
                vec![root.clone()],
                "{command}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_targets_preserve_logical_paths_and_physical_cd_flags() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("deep");
        std::fs::create_dir(&deep).unwrap();
        std::os::unix::fs::symlink("..", deep.join("link")).unwrap();
        let parent = root.parent().unwrap().to_path_buf();
        for (command, expected) in [
            ("cd link && cd ..", vec![root.clone(), deep.clone()]),
            (
                "pushd link >/dev/null && cd ..",
                vec![root.clone(), deep.clone()],
            ),
            ("cd -- link && cd ..", vec![root.clone(), deep.clone()]),
            ("cd link/..", vec![deep.clone()]),
            ("cd -P link && cd ..", vec![root.clone(), parent.clone()]),
            ("cd -P link/..", vec![parent.clone()]),
            ("cd -P -L link && cd ..", vec![root.clone(), deep.clone()]),
            ("cd -L -P link && cd ..", vec![root.clone(), parent.clone()]),
            ("cd -PL link && cd ..", vec![root.clone(), deep.clone()]),
            ("cd -LP link && cd ..", vec![root.clone(), parent.clone()]),
            ("cd '-P' link && cd ..", vec![root.clone(), parent.clone()]),
        ] {
            let output = std::process::Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    &format!("{command} && pwd -P"),
                ])
                .current_dir(&deep)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            assert!(output.status.success(), "{command}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                expected.last().unwrap().to_str().unwrap(),
                "{command}"
            );
            assert_eq!(directory_paths(command, &deep), expected, "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn top_level_directory_targets_resolve_symlinks_even_with_missing_children() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::os::unix::fs::symlink(&sibling, checkout.join("link")).unwrap();
        assert_eq!(
            directory_paths("cd link/missing", &checkout),
            vec![sibling.canonicalize().unwrap().join("missing")]
        );
    }

    #[test]
    fn unknown_directory_never_produces_a_blanket_ask() {
        let project = tempfile::tempdir().unwrap();
        assert!(external_ask_shapes("cd \"$TARGET\" && rm \"$NAME\"", project.path()).is_empty());
        assert!(
            external_ask_shapes("cd \"$TARGET\" && make 2>&1 > /dev/null", project.path())
                .is_empty()
        );
        assert_unknown_cwd_ask("cd \"$TARGET\" && rm -rf build '*/*.txt'", project.path());
    }

    #[cfg(unix)]
    #[test]
    fn literal_absolute_directory_change_ends_the_unknown_state() {
        let project = tempfile::tempdir().unwrap();
        let usr = vec![(
            vec!["/usr/aft-scan-probe".to_string()],
            vec!["/usr/aft-scan-probe".to_string()],
        )];
        assert_eq!(
            external_ask_shapes(
                "cd \"$TARGET\" && cd /usr && rm aft-scan-probe",
                project.path()
            ),
            [
                (vec!["/usr/*".to_string()], vec!["/usr/*".to_string()]),
                usr[0].clone()
            ]
        );
        assert_eq!(
            external_ask_shapes("cd \"$TARGET\" && rm /usr/aft-scan-probe", project.path()),
            usr
        );
        let inside = project.path().display().to_string();
        assert!(external_ask_shapes(
            &format!("cd \"$TARGET\" && cd '{inside}' && rm notes.txt"),
            project.path()
        )
        .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn trailing_redirect_after_a_list_belongs_to_the_last_command() {
        let project = tempfile::tempdir().unwrap();
        for (command, target) in [
            ("cd /usr && echo hi > out.txt", "/usr/out.txt"),
            (
                "true && echo hi > /usr/aft-scan-probe",
                "/usr/aft-scan-probe",
            ),
            ("echo hi | cat > /usr/aft-scan-probe", "/usr/aft-scan-probe"),
        ] {
            let mut expected = Vec::new();
            if command.starts_with("cd ") {
                expected.push((vec!["/usr/*".to_string()], vec!["/usr/*".to_string()]));
            }
            expected.push((vec![target.to_string()], vec![target.to_string()]));
            assert_eq!(
                external_ask_shapes(command, project.path()),
                expected,
                "{command}"
            );
        }
        assert_eq!(
            external_ask_shapes("echo hi > out.txt && cd /usr", project.path()),
            [(vec!["/usr/*".to_string()], vec!["/usr/*".to_string()])]
        );
    }

    #[cfg(windows)]
    #[test]
    fn external_target_dedup_normalizes_windows_path_spellings() {
        for (plain, verbatim) in [
            (r"D:/a/aft/file.txt", r"\\?\d:\a\aft\file.txt"),
            (
                r"\\server\share\folder\file.txt",
                r"\\?\UNC\server\share\folder\file.txt",
            ),
        ] {
            assert_external_target_dedup(plain, verbatim);
        }
    }

    #[test]
    fn external_target_dedup_preserves_distinct_paths_and_kinds() {
        assert_external_target_dedup("dir/file.txt", "dir/file.txt");
    }

    fn assert_external_target_dedup(alias: &str, first: &str) {
        use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
        let original = AccessGrant {
            path: PathBuf::from(first),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        let pattern = "unchanged-host-pattern/*";
        let ask = |target| PermissionAsk {
            kind: PermissionKind::ExternalDirectory,
            patterns: vec![pattern.into()],
            always: vec![pattern.into()],
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: vec![target],
        };
        let mut asks = Vec::new();
        let mut seen = HashSet::new();
        let alias = AccessGrant {
            path: PathBuf::from(alias),
            ..original.clone()
        };
        push_ask(&mut asks, &mut seen, ask(original.clone()));
        push_ask(&mut asks, &mut seen, ask(alias.clone()));
        assert_eq!(asks.len(), 1);
        assert_eq!(
            asks[0].targets,
            [original.clone()],
            "equivalent targets should merge without rewriting the first spelling"
        );

        let subtree = AccessGrant {
            kind: GrantKind::Subtree,
            ..original.clone()
        };
        let sibling = AccessGrant {
            path: original.path.with_file_name("other.txt"),
            ..original.clone()
        };
        push_ask(&mut asks, &mut seen, ask(subtree.clone()));
        push_ask(
            &mut asks,
            &mut seen,
            ask(AccessGrant {
                operation: AccessOperation::Write,
                ..alias.clone()
            }),
        );
        push_ask(&mut asks, &mut seen, ask(alias));
        push_ask(&mut asks, &mut seen, ask(sibling.clone()));
        // A write grant already covers reads of the same path and kind. It
        // must not widen to the subtree or a sibling, or lose write on a later read.
        assert_eq!(
            asks[0].targets,
            [
                AccessGrant {
                    operation: AccessOperation::Write,
                    ..original
                },
                subtree,
                sibling,
            ]
        );
        assert_eq!(asks[0].patterns, [pattern]);
        assert_eq!(asks[0].always, [pattern]);
    }

    fn expected_new_file(scan_cwd: &Path, file: &str) -> PathBuf {
        // The output doesn't exist yet. Canonicalize its existing parent on
        // Unix to account for temp directory aliases such as macOS's /var.
        #[cfg(unix)]
        let scan_cwd = &scan_cwd.canonicalize().unwrap();
        crate::bash_permissions::normalize_path(&scan_cwd.join(file))
    }

    #[test]
    fn pwd_expands_against_scan_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let scan_cwd = temp.path().join("project").join("subdir");
        std::fs::create_dir_all(&scan_cwd).unwrap();

        let path = arg_path("$PWD/output.log", Some(&scan_cwd)).unwrap();

        assert_eq!(path, expected_new_file(&scan_cwd, "output.log"));
    }

    #[test]
    fn dynamic_file_arg_is_reported_as_dynamic_target() {
        let target = path_arg_target(r#""$DEST/file""#, Some(Path::new("/tmp")));

        assert!(matches!(target, PathArgTarget::Dynamic));
    }

    #[test]
    fn relative_redirect_target_resolves_against_scan_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let scan_cwd = temp.path().join("outside");
        std::fs::create_dir_all(&scan_cwd).unwrap();

        let path = arg_path("./file.log", Some(&scan_cwd)).unwrap();

        assert_eq!(path, expected_new_file(&scan_cwd, "file.log"));
    }

    #[test]
    fn dev_fd_accepts_only_numeric_descriptors() {
        // `/dev/fd/2` is a process file descriptor; `/dev/fd/../sda` resolves
        // to a real block device. The scanner fails closed on the latter.
        for arg in ["/dev/fd/0", "/dev/fd/2", "/dev/fd/255"] {
            assert!(
                matches!(
                    path_arg_target(arg, Some(Path::new("/tmp"))),
                    PathArgTarget::None
                ),
                "expected {arg} to be skipped as a device path"
            );
        }
        // Every other path below `/dev/fd` leads through this process's own
        // descriptors, which the shell running the command does not share,
        // so the scan can't place it and asks for the folder and the exact
        // command.
        for (arg, expected) in [
            ("/dev/fd/../sda", "/dev/fd"),
            ("/dev/fd/", "/dev/fd"),
            ("/dev/fd/2x", "/dev/fd/2x"),
            ("/dev/fd/2/x", "/dev/fd/2/x"),
        ] {
            let closed = match path_arg_target(arg, Some(Path::new("/tmp"))) {
                PathArgTarget::Paths(_, process) => {
                    cfg!(unix)
                        && matches!(process.as_slice(), [path] if path.path == Path::new(expected))
                }
                PathArgTarget::RelativeToUnknown => !cfg!(unix),
                _ => false,
            };
            assert!(closed, "expected {arg} to be unknown (fail closed)");
        }
    }

    #[test]
    fn device_paths_are_skipped_before_canonicalization() {
        // On Linux /dev/stderr is a symlink chain ending at the TTY (or a
        // pipe inode under CI), so the device check must run on the raw
        // path — after canonicalize it no longer matches the allowlist.
        for arg in ["/dev/stderr", "/dev/stdin", "/dev/stdout", "/dev/fd/2"] {
            let target = path_arg_target(arg, Some(Path::new("/tmp")));
            assert!(
                matches!(target, PathArgTarget::None),
                "expected {arg} to be skipped as a device path"
            );
        }
    }

    #[test]
    fn dev_null_redirect_does_not_trigger_permission_ask() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        let ctx = ScannerFixture(std::sync::Arc::new(crate::config::Config {
            project_root: Some(project_root.clone()),
            bash_permissions: true,
            ..crate::config::Config::default()
        }));

        let asks = scan_with_cwd("echo test 2>/dev/null", &ctx, &project_root);

        let external_asks: Vec<_> = asks
            .iter()
            .filter(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory))
            .collect();
        assert!(
            external_asks.is_empty(),
            "Expected no external directory asks for /dev/null redirect, got: {:?}",
            external_asks
        );
        // The absence above is only meaningful if the scanner is discriminating
        // rather than silent: a scanner stubbed to return nothing would satisfy
        // it. Pin the positive half — the command itself stays gated.
        assert!(
            asks.iter()
                .any(|ask| matches!(ask.kind, PermissionKind::Bash)
                    && ask.patterns.iter().any(|pattern| pattern.contains("echo"))),
            "the echo command must still produce a command-specific bash ask: {asks:?}"
        );
    }

    #[test]
    fn dev_stderr_redirect_does_not_trigger_permission_ask() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        let ctx = ScannerFixture(std::sync::Arc::new(crate::config::Config {
            project_root: Some(project_root.clone()),
            bash_permissions: true,
            ..crate::config::Config::default()
        }));

        let asks = scan_with_cwd("some-command 2>/dev/stderr", &ctx, &project_root);

        let external_asks: Vec<_> = asks
            .iter()
            .filter(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory))
            .collect();
        assert!(
            external_asks.is_empty(),
            "Expected no external directory asks for /dev/stderr redirect, got: {:?}",
            external_asks
        );
        // See dev_null_redirect_does_not_trigger_permission_ask: pin the
        // positive half so a silent scanner cannot satisfy the absence.
        assert!(
            asks.iter()
                .any(|ask| matches!(ask.kind, PermissionKind::Bash)
                    && ask
                        .patterns
                        .iter()
                        .any(|pattern| pattern.contains("some-command"))),
            "the command must still produce a command-specific bash ask: {asks:?}"
        );
    }

    /// An external path outside the project must produce an external_directory
    /// ask. The sibling tests all assert that specific paths do NOT produce one
    /// (device files, /dev/null, temp dirs), so deleting the ask entirely — as
    /// opposed to inverting the guard that suppresses it — satisfies every one
    /// of them. Guards have two failure directions and only the suppression
    /// direction was covered here.
    // Unix-only: the target must be outside BOTH the project and the system
    // temp tree (tempfile roots live under the temp tree, which is exempt by
    // design), and /etc is the portable Unix path that satisfies both.
    #[cfg(unix)]
    fn external_asks(command: &str, project: &Path) -> Vec<String> {
        scan_with_project_root(command, project, project)
            .into_iter()
            .filter(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory))
            .flat_map(|ask| ask.patterns)
            .collect()
    }

    // Temporary directories never need an external-directory ask, so these
    // tests point at `/usr`, which exists outside every test project.
    #[cfg(unix)]
    #[test]
    fn partly_quoted_absolute_path_is_not_treated_as_relative() {
        let project = tempfile::tempdir().unwrap();
        let asks = external_asks(r#"rm "/usr"/aft-scan-probe"#, project.path());
        assert_eq!(asks, vec!["/usr/aft-scan-probe".to_string()]);
        assert_eq!(unquote(r#""/etc"/'pass'wd"#), "/etc/passwd");
        assert_eq!(unquote(r#"'a"b'"c'd""#), "a\"bc'd");
    }

    #[cfg(unix)]
    #[test]
    fn outside_workdir_reads_do_not_use_the_artifact_exemption() {
        let project = tempfile::tempdir().unwrap();
        let outside = Path::new("/usr").canonicalize().unwrap();
        for (command, cwd) in [("cd /usr && ls", project.path()), ("ls", outside.as_path())] {
            let asks = scan_with_syntax(
                command,
                project.path(),
                cwd,
                Some(&|_| true),
                ShellSyntax::Bash,
            );
            let targets: Vec<_> = asks.into_iter().flat_map(|ask| ask.targets).collect();
            assert_eq!(
                targets,
                [AccessGrant {
                    path: outside.clone(),
                    kind: GrantKind::Subtree,
                    operation: AccessOperation::Read,
                }],
                "{command}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_move_and_install_scan_each_operand_with_its_own_access() {
        use AccessOperation::{Read, Write};

        let project = tempfile::tempdir().unwrap();
        for (command, source, destination) in [
            ("cp -R /usr/aft-in /usr/aft-out", Read, Some(Write)),
            ("cp -- /usr/aft-in /usr/aft-out", Read, Some(Write)),
            ("cp -t /usr/aft-out /usr/aft-in", Read, Some(Write)),
            (
                "cp --target-directory='/usr/aft-out' /usr/aft-in",
                Read,
                Some(Write),
            ),
            ("cp /usr/aft-in \"$TARGET\"", Read, None),
            ("mv /usr/aft-in /usr/aft-out", Write, Some(Write)),
            (
                "mv --target-directory /usr/aft-out /usr/aft-in",
                Write,
                Some(Write),
            ),
            ("install -m 755 /usr/aft-in /usr/aft-out", Read, Some(Write)),
            ("install -d /usr/aft-in /usr/aft-out", Write, Some(Write)),
        ] {
            let asks = scan_with_syntax(
                command,
                project.path(),
                project.path(),
                Some(&|_| true),
                ShellSyntax::Bash,
            );
            let targets = asks
                .into_iter()
                .flat_map(|ask| ask.targets)
                .map(|target| (target.path, target.operation))
                .collect::<Vec<_>>();
            let expected = [(PathBuf::from("/usr/aft-in"), source)]
                .into_iter()
                .chain(destination.map(|mode| (PathBuf::from("/usr/aft-out"), mode)))
                .collect::<Vec<_>>();
            assert_eq!(targets, expected, "{command}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_scan_their_outside_locations_not_the_stored_text() {
        let project = tempfile::tempdir().unwrap();
        for (command, expected) in [
            (
                "ln -s /usr/aft-in /usr/aft-out",
                &["/usr/aft-out", "/usr/aft-out/aft-in"][..],
            ),
            (
                "ln -st/usr/aft-out /usr/aft-in",
                &["/usr/aft-out/aft-in"][..],
            ),
        ] {
            let asks = scan_with_syntax(
                command,
                project.path(),
                project.path(),
                Some(&|_| true),
                ShellSyntax::Bash,
            );
            let targets = asks
                .into_iter()
                .flat_map(|ask| ask.targets)
                .collect::<Vec<_>>();
            assert_eq!(targets.len(), expected.len(), "{command}: {targets:?}");
            for path in expected {
                assert!(
                    targets.iter().any(|target| target.path == Path::new(path)
                        && target.operation == AccessOperation::Write),
                    "{command}: {targets:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pushd_and_popd_move_the_scan_directory() {
        let project = tempfile::tempdir().unwrap();
        let asks = external_asks("pushd /usr && rm aft-scan-probe", project.path());
        assert_eq!(asks, ["/usr/*", "/usr/aft-scan-probe"]);
        let asks = external_asks("pushd /usr && popd && rm aft-scan-probe", project.path());
        assert_eq!(asks, ["/usr/*"]);
    }

    #[test]
    fn bare_cd_moves_the_scan_directory_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut scan_cwd = Some(temp.path().to_path_buf());
        let mut stack = super::super::tracked_cwd::DirStack::default();
        let parts = |words: &[&str]| {
            words
                .iter()
                .map(|word| Part {
                    text: word.to_string(),
                })
                .collect::<Vec<_>>()
        };
        track_cwd_change(
            "cd",
            &parts(&["cd", "-P"]),
            Some(&home),
            false,
            &|_| true,
            &mut scan_cwd,
            &mut stack,
        );
        assert_eq!(scan_cwd, Some(resolve_existing(&home)));
        track_cwd_change(
            "cd",
            &parts(&["cd", "-"]),
            Some(&home),
            false,
            &|_| true,
            &mut scan_cwd,
            &mut stack,
        );
        assert_eq!(scan_cwd, None, "cd - goes to an unknown directory");
    }

    #[test]
    fn home_directory_changes_preserve_complete_operands() {
        let project = tempfile::tempdir().unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set for shell tests"));
        let cases = [
            ("cd ~/sub/dir || exit 1; cp rel/a rel/b", "sub/dir"),
            ("cd ~/x && cp rel/a rel/b", "x"),
            ("cd ~ && cp rel/a rel/b", ""),
            (r#"cd "$HOME/x"; cp rel/a rel/b"#, "x"),
        ];
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (command, suffix) in cases {
            let tree = parse_tree(command).unwrap();
            let mut nodes = Vec::new();
            collect_commands(tree.root_node(), &mut nodes);
            let parts = command_parts(command, nodes[0]);
            let mut cwd = Some(project.path().to_path_buf());
            track_cwd_change(
                "cd",
                &parts,
                Some(&home),
                false,
                &|_| true,
                &mut cwd,
                &mut Default::default(),
            );
            actual.push((command, cwd));
            // `cd` keeps the logical spelling bash gives `$PWD`.
            expected.push((
                command,
                Some(super::super::normalize_path(&home.join(suffix))),
            ));
        }
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[test]
    fn tilde_prefixes_expand_before_the_external_directory_check() {
        // A fixed project path keeps the result independent of where the
        // checkout lives (the system temp folder is exempt from these asks).
        let project = Path::new("/aft-tilde-fixture/project");
        let external = |command: &str| {
            scan_with_project_root(command, project, project)
                .into_iter()
                .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
                .flat_map(|ask| ask.patterns)
                .collect::<Vec<_>>()
        };
        let root_home = user_home("root").expect("the root account has a home directory");
        let root = external("echo fixture >> ~root/.profile");
        assert!(
            root.iter()
                .any(|pattern| pattern.starts_with(&*root_home.to_string_lossy())),
            "{root:?}"
        );
        // A quoted tilde is a literal folder name inside the working folder.
        for command in [
            "touch '~root/file'",
            "echo fixture > \"~root\"/f",
            "echo fixture > \\~root/f",
            "echo fixture > '~-/f'",
        ] {
            assert!(external(command).is_empty(), "{command}");
        }
        let temp = tempfile::tempdir().unwrap();
        for command in [
            "echo fixture > ~+/f",
            "echo fixture > ~-/f",
            "echo fixture > ~2/f",
            "echo fixture > ~+1/f",
            "echo fixture > ~aft-no-such-user-fixture/f",
            "touch ~-/f",
        ] {
            assert_unknown_cwd_ask(command, temp.path());
        }
        // This scanner refuses a write to PWD outright.
        assert!(scan_with_project_root(
            "export PWD=/etc; echo fixture > ~+/f",
            temp.path(),
            temp.path()
        )
        .iter()
        .any(|ask| ask.unreadable));
    }

    #[test]
    fn home_directory_change_guards_preserve_known_targets() {
        let cwd = tempfile::tempdir().unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set for shell tests"));
        for (command, suffix) in [
            ("cd ~/sub/dir || exit 1; cp rel/a rel/b", "sub/dir"),
            ("cd ~/x && cp rel/a rel/b", "x"),
            ("cd ~ && cp rel/a rel/b", ""),
        ] {
            let asks = scan_with_project_root(command, &home.join(suffix), cwd.path());
            assert!(
                asks.iter().all(|ask| ask.reason.is_none()),
                "{command}: {asks:?}"
            );
            assert!(
                asks.iter()
                    .all(|ask| ask.kind != PermissionKind::ExternalDirectory),
                "{command}: {asks:?}"
            );
        }
    }

    #[test]
    fn variable_directory_changes_never_fall_back_to_home() {
        let project = tempfile::tempdir().unwrap();
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for command in [
            "w=~/x/y; cd $w || exit 1; cp rel/a rel/b",
            r#"w=~/x/y; cd "$w" || exit 1; cp rel/a rel/b"#,
            "w=~/x/y; cd ${w} || exit 1; cp rel/a rel/b",
        ] {
            let asks = scan_with_project_root(command, project.path(), project.path());
            let unknown = asks
                .iter()
                .any(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON));
            let targets: Vec<_> = asks
                .iter()
                .flat_map(|ask| ask.targets.iter().map(|target| target.path.clone()))
                .collect();
            actual.push((command, unknown, targets));
            expected.push((command, true, Vec::<PathBuf>::new()));
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn variable_directory_change_in_worktree_command_keeps_paths_unknown() {
        use crate::access_policy::AccessOperation;

        let project = tempfile::tempdir().unwrap();
        let command = concat!(
            "cd ~/Work/Projects/CortexKit/aft || exit 1; ",
            "w=~/Work/Projects/CortexKit-scratch/aft-drop-stale-lock; ",
            "[ -d \"$w\" ] && git worktree remove --force -- \"$w\"; ",
            "git worktree add -q -b land/drop-stale-plugin-lockfile -- \"$w\" origin/main ",
            "&& cd $w || exit 1; git rm -q packages/opencode-plugin/bun.lock; ",
            "cp benchmarks/aft-search/slice-descriptors/a.json ",
            "benchmarks/aft-search/slice-descriptors/b.json"
        );
        assert_unknown_cwd_ask(command, project.path());
        // The copy's relative operands follow an unknown `cd`, so they must
        // not resolve to a target against the folder before it. The only
        // target left is the first `cd` destination, written by git.
        let asks = scan_with_project_root(command, project.path(), project.path());
        let targets: Vec<_> = asks.iter().flat_map(|ask| &ask.targets).collect();
        assert!(
            targets.iter().all(|target| {
                target.path.ends_with("Work/Projects/CortexKit/aft")
                    && target.operation == AccessOperation::Write
            }),
            "{asks:?}"
        );
    }

    #[test]
    fn variable_directory_change_cannot_inherit_home_project_exemption() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set for shell tests"));
        assert_unknown_cwd_ask("w=/usr; cd $w || exit 1; cp rel/a rel/b", &home);
    }

    #[test]
    fn external_path_outside_the_project_still_asks() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        let ctx = ScannerFixture(std::sync::Arc::new(crate::config::Config {
            project_root: Some(project_root.clone()),
            bash_permissions: true,
            ..crate::config::Config::default()
        }));

        let asks = scan_with_cwd("cat /etc/hosts", &ctx, &project_root);

        assert!(
            asks.iter()
                .any(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory)),
            "reading outside the project must require an external_directory ask: {asks:?}"
        );
    }

    /// A scanner stubbed to one blanket ask must fail this, which is what the
    /// sibling absence assertions cannot detect alone: every vector in this
    /// module expects an ask, so a constant-ask implementation satisfies all of
    /// them. Discriminating behavior is the property under test — different
    /// commands, different asks.
    #[test]
    fn scanner_discriminates_between_commands_rather_than_asking_blanket() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        let ctx = ScannerFixture(std::sync::Arc::new(crate::config::Config {
            project_root: Some(project_root.clone()),
            bash_permissions: true,
            ..crate::config::Config::default()
        }));

        let git = scan_with_cwd("git status", &ctx, &project_root);
        let echo = scan_with_cwd("echo hello", &ctx, &project_root);

        let patterns = |asks: &[PermissionAsk]| {
            asks.iter()
                .flat_map(|ask| ask.patterns.clone())
                .collect::<Vec<_>>()
        };
        let git_patterns = patterns(&git);
        let echo_patterns = patterns(&echo);

        assert_ne!(
            git_patterns, echo_patterns,
            "different commands must yield different asks; identical patterns mean the \
             scanner is not reading the command: git={git_patterns:?} echo={echo_patterns:?}"
        );
        assert!(
            git_patterns.iter().any(|pattern| pattern.contains("git")),
            "the git ask must name git: {git_patterns:?}"
        );
        assert!(
            !git_patterns.iter().any(|pattern| pattern == "*"),
            "a well-formed command must not fall back to the wildcard ask: {git_patterns:?}"
        );
    }
}
