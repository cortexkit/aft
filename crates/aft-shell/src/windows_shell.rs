//! Shared Windows shell selection for foreground and background bash commands.
//!
//! Prefer a POSIX shell so bash syntax is interpreted as bash:
//!   1. `$SHELL`, if it resolves to a recognized POSIX shell.
//!   2. Git for Windows' bundled `bash.exe`.
//!   3. `pwsh.exe` (PowerShell 7+).
//!   4. `powershell.exe` (Windows PowerShell 5.1).
//!   5. `cmd.exe` (universal floor — always reachable on every Windows SKU).
//!
//! POSIX shells (bash, sh, zsh, ksh, dash) are invoked as `<shell> -c <cmd>`
//! the same way Unix does. PowerShell variants take their `-Command` shape;
//! cmd.exe takes `/D /C`.
//!
//! Compiled on all platforms so shell selection and retry decisions can be
//! tested without launching a Windows process.

#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// POSIX shells that can be invoked as `<shell> -c <command>`. Matches
/// OpenCode's `POSIX` set in `packages/opencode/src/shell/shell.ts`.
const POSIX_NAMES: &[&str] = &["bash", "sh", "zsh", "ksh", "dash"];

/// Environment variable through which the cmd background wrapper receives the
/// user command; see [`WindowsShell::wrapper_script`].
pub(crate) const CMD_WRAPPER_COMMAND_ENV: &str = "AFT_CMD_WRAPPER_COMMAND";

mod chosen;
mod git_bash;
pub use chosen::{same_shell_for_call, SameShell};
#[path = "windows_shell/testable_types.rs"]
pub(crate) mod testable_types;
pub(crate) use testable_types::{CandidateFailure, PipedAttemptError, WindowsShell};
#[cfg(any(windows, test, feature = "test-support"))]
pub(crate) mod mxc;

impl WindowsShell {
    /// Binary path to spawn. PowerShell/cmd variants resolve via PATH lookup;
    /// `Posix` carries an already-absolute path resolved at candidate-build
    /// time so we don't accidentally pick a different bash.exe later.
    pub(crate) fn binary(&self) -> std::borrow::Cow<'_, str> {
        match self {
            WindowsShell::Pwsh => std::borrow::Cow::Borrowed("pwsh.exe"),
            WindowsShell::Powershell => std::borrow::Cow::Borrowed("powershell.exe"),
            WindowsShell::Cmd => std::borrow::Cow::Borrowed("cmd.exe"),
            WindowsShell::Posix(path) => std::borrow::Cow::Owned(path.display().to_string()),
        }
    }

    /// What to start for this shell. A PowerShell that was installed after AFT
    /// started may not be on AFT's own `PATH`, so it is named by its place.
    #[cfg(windows)]
    pub(crate) fn launch_program(&self) -> OsString {
        let name = self.binary();
        if matches!(self, WindowsShell::Pwsh | WindowsShell::Powershell)
            && which::which(name.as_ref()).is_err()
        {
            if let Ok(path) = crate::effective_path::which_installed(&name) {
                return path.into_os_string();
            }
        }
        name.into_owned().into()
    }

    /// Argument vector to pass alongside the user's command string.
    /// PowerShell variants take `-Command <string>`; cmd takes `/D /C <string>`
    /// (`/D` disables AutoRun macros that could otherwise inject env-trust
    /// behavior into our isolated invocation); POSIX shells take `-c <string>`.
    pub(crate) fn args<'a>(&'a self, command: &'a str) -> Vec<&'a str> {
        match self {
            WindowsShell::Pwsh | WindowsShell::Powershell => vec![
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                command,
            ],
            WindowsShell::Cmd => vec!["/D", "/C", command],
            WindowsShell::Posix(_) => vec!["-c", command],
        }
    }

    /// Args for invoking a private wrapper file without executing a PowerShell script file.
    /// Returns owned strings so callers can pass temporary wrapper paths.
    pub(crate) fn wrapper_file_args(&self, wrapper_path: &Path) -> Vec<String> {
        match self {
            // Disable registry AutoRun before cmd reads and executes the wrapper.
            WindowsShell::Cmd => vec!["/D".into(), "/c".into(), wrapper_path.display().to_string()],
            WindowsShell::Pwsh | WindowsShell::Powershell => vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                // Execution policy can forbid unsigned .ps1 files, including
                // under Group Policy. Reading our private wrapper as command
                // text keeps the launch subject to command, not script, policy.
                "-Command".into(),
                format!(
                    "& ([scriptblock]::Create([System.IO.File]::ReadAllText({})))",
                    powershell_single_quote(&wrapper_path.display().to_string())
                ),
            ],
            WindowsShell::Posix(_) => vec![wrapper_path.display().to_string()],
        }
    }

    /// Build a `Command` that runs an inline background wrapper script.
    ///
    /// Production background bash writes private wrapper files, so paths
    /// containing `!` remain literal and cmd.exe does not have to parse a long inline wrapper. This
    /// helper is retained for tests that exercise the legacy shell-arg shape.
    #[allow(dead_code)]
    pub(crate) fn bg_command(&self, wrapper: &str) -> Command {
        let binary = self.binary();
        let mut cmd = Command::new(binary.as_ref());
        // PowerShell variants accept the wrapper string directly via
        // `-Command`; the shell's `-Command` parser is generally happy
        // with embedded quotes when the script doesn't contain literal
        // `"` (we use only single quotes in the PS wrapper for that
        // reason — see `wrapper_script` for `Pwsh|Powershell`).
        //
        // For cmd.exe the wrapper contains `cmd_quote`-quoted paths
        // which CAN survive cmd's /C parser, but only if we add `/S`
        // to enable simple-quote-stripping mode. Even with /S the
        // interaction with Rust's std-lib argument quoting is fragile,
        // so we rely on `args()` for cmd and live with the constraints.
        //
        // `/D` skips AutoRun macros; `/S` enables simple quote-stripping.
        //
        // POSIX shells (git-bash etc.) take `-c <wrapper>` and execute
        // the wrapper as a normal shell script — the wrapper's `trap` and
        // `printf "$?"` mechanics are POSIX-standard, so no special flags.
        match self {
            WindowsShell::Pwsh | WindowsShell::Powershell => {
                cmd.args(self.args(wrapper));
            }
            WindowsShell::Cmd => {
                cmd.args(["/D", "/S", "/C", wrapper]);
            }
            WindowsShell::Posix(_) => {
                cmd.args(["-c", wrapper]);
            }
        }
        cmd
    }

    /// Build shell text for a background command. PowerShell status is recorded
    /// by the cmd waiter when available. The direct PowerShell fallback records
    /// normal-return status; cmd and POSIX wrappers publish their own markers.
    ///
    /// On Windows the sandbox is never active (`native_sandbox_enforced` is
    /// `cfg!(unix)`-gated; strict refuses and relaxed reports unenforced denies),
    /// meaning every Windows bash child runs unconfined with full user rights
    /// and is authoritative for its own exit code. Windows also has no zombie
    /// reaping, so once the spawning daemon's child handle closes across a
    /// detach/rebind the exit code is unrecoverable daemon-side — only a
    /// child-side waiter or wrapper records it. The write goes into the child-writable
    /// `io/` directory via temp-file + atomic replacement: an in-place write
    /// is refused because the daemon retains the pre-opened `io/exit` handle,
    /// but the rename succeeds (the retained handle is opened with
    /// `FILE_SHARE_DELETE`) and atomically swaps in a fully-written file, so the
    /// daemon's fresh open in `read_exit_marker` never observes a partial value.
    /// (Verified empirically on native Windows.)
    ///
    /// PowerShell and cmd do not expose a portable per-segment pipeline status
    /// array, so Windows wrappers intentionally record only the overall exit
    /// code. Unix bash/zsh pipeline diagnostics live in the Unix payload wrapper.
    pub(crate) fn wrapper_script(&self, command: &str, exit_path: &Path) -> String {
        match self {
            WindowsShell::Pwsh | WindowsShell::Powershell => powershell_payload(
                command,
                (!crate::bash_background::windows_waiter::available()).then_some(exit_path),
            ),
            WindowsShell::Cmd => {
                // Written to a `.bat` invoked as `cmd /D /C <wrapper.bat>`.
                // The user command does not appear in the file: batch
                // parsing would give `%1` and unmatched `%` batch-parameter
                // meaning, and an `exit` in the command would end the
                // wrapper before it records the exit marker. Instead the
                // caller passes the command in `CMD_WRAPPER_COMMAND_ENV`
                // and a child `cmd /D /S /C` runs it with the same
                // command-line semantics as a foreground cmd command.
                // Delayed expansion inserts the value after the wrapper
                // line is parsed, so its `&`, `|`, `%` and quotes reach the
                // child unchanged. It is switched off again before the
                // marker lines so a literal `!` in their paths survives.
                let tmp_path = format!("{}.tmp", exit_path.display());
                format!(
                    concat!(
                        "@echo off\r\n",
                        "setlocal EnableDelayedExpansion\r\n",
                        "cmd.exe /D /S /C \"!{env}!\"\r\n",
                        "endlocal & set CODE=%ERRORLEVEL%\r\n",
                        "echo %CODE% > {tmp}\r\n",
                        "move /Y {tmp} {exit} > nul\r\n",
                        "exit /B %CODE%\r\n"
                    ),
                    env = CMD_WRAPPER_COMMAND_ENV,
                    tmp = batch_quote(&tmp_path),
                    exit = batch_quote(&exit_path.display().to_string())
                )
            }
            WindowsShell::Posix(shell_path) => {
                // git-bash speaks POSIX: same temp-file + `mv` rename. Single-
                // quote the user command so embedded `;`/`&`/`$` stay literal.
                // Use the shell's default utility path for the marker rename:
                // the command's own PATH may not include Git Bash utilities.
                let exit_str = exit_path.display().to_string();
                let tmp_path = format!("{}.tmp", exit_str);
                format!(
                    "{} -c {} ; printf '%s' \"$?\" > {} && command -p mv {} {}",
                    posix_single_quote(&shell_path.display().to_string()),
                    posix_single_quote(command),
                    posix_single_quote(&tmp_path),
                    posix_single_quote(&tmp_path),
                    posix_single_quote(&exit_str),
                )
            }
        }
    }

    /// Environment the wrapper written by [`Self::wrapper_script`] needs at
    /// run time. Only the cmd wrapper reads its command from the environment;
    /// callers apply this after the request environment so it cannot be
    /// overridden.
    pub(crate) fn wrapper_environment<'a>(
        &self,
        command: &'a str,
    ) -> Option<(&'static str, &'a str)> {
        matches!(self, WindowsShell::Cmd).then_some((CMD_WRAPPER_COMMAND_ENV, command))
    }

    pub(crate) fn wrapper_script_bytes(&self, command: &str, exit_path: &Path) -> Vec<u8> {
        let script = self.wrapper_script(command, exit_path);
        match self {
            WindowsShell::Pwsh | WindowsShell::Powershell => {
                let mut bytes = vec![0xEF, 0xBB, 0xBF];
                bytes.extend_from_slice(script.as_bytes());
                bytes
            }
            WindowsShell::Cmd | WindowsShell::Posix(_) => script.into_bytes(),
        }
    }

    fn memory_gate_script(&self, exit_path: &Path) -> String {
        match self {
            // PowerShell console reads can block during ConPTY initialization.
            // A private file gate leaves terminal input available for the command.
            Self::Pwsh | Self::Powershell => format!("$aftMemoryDeadline = [DateTime]::UtcNow.AddSeconds(30)\r\nwhile (-not (Test-Path -LiteralPath '{}')) {{ if ([DateTime]::UtcNow -ge $aftMemoryDeadline) {{ exit 125 }}; Start-Sleep -Milliseconds 10 }}\r\n", memory_gate_path(exit_path).display().to_string().replace('\'', "''")),
            // SET /P leaves the variable unchanged at EOF or on an empty line.
            Self::Cmd => "@set \"_aft_memory_ready=\"\r\n\
                          @set /p _aft_memory_ready=\r\n\
                          @if not defined _aft_memory_ready exit /B 125\r\n\
                          @if not \"%_aft_memory_ready%\"==\"aft-memory-ready\" exit /B 125\r\n".into(),
            Self::Posix(_) => "read -r _aft_memory_ready && [ \"$_aft_memory_ready\" = aft-memory-ready ] || exit 125\n".into(),
        }
    }

    pub(crate) fn memory_gated_wrapper_bytes(&self, command: &str, exit_path: &Path) -> Vec<u8> {
        let script = format!(
            "{}{}",
            self.memory_gate_script(exit_path),
            self.wrapper_script(command, exit_path)
        );
        let mut bytes = if matches!(self, Self::Pwsh | Self::Powershell) {
            vec![0xEF, 0xBB, 0xBF]
        } else {
            Vec::new()
        };
        bytes.extend_from_slice(script.as_bytes());
        bytes
    }

    /// Keep command text off the Windows command line and inside the task's
    /// private directory. The wrapper is read as text, never executed as a .ps1.
    pub(crate) fn write_wrapper(
        &self,
        command: &str,
        exit_path: &Path,
        wrapper_path: &Path,
    ) -> std::io::Result<()> {
        crate::private_storage::write(wrapper_path, self.wrapper_script_bytes(command, exit_path))
    }

    /// Preserve the original single-shell path when cmd cannot retain the
    /// requested working folder or cannot transport the generated invocation.
    /// For network-share (UNC) paths, long working folders, and environment or
    /// transport edge cases, live calls still obtain the real process exit code.
    /// An explicit `exit N` skips this wrapper's marker, so losing the daemon's
    /// child handle before it records that code can leave a detached piped task
    /// as `FateUnknown`.
    pub(crate) fn write_direct_wrapper(
        &self,
        command: &str,
        exit_path: &Path,
        wrapper_path: &Path,
        memory_gated: bool,
    ) -> std::io::Result<()> {
        let gate = if memory_gated {
            self.memory_gate_script(exit_path)
        } else {
            String::new()
        };
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(
            format!("{gate}{}", powershell_payload(command, Some(exit_path))).as_bytes(),
        );
        crate::private_storage::write(wrapper_path, bytes)
    }
}

fn memory_gate_path(exit_path: &Path) -> PathBuf {
    exit_path.with_extension("memory-ready")
}

pub(crate) fn release_memory_file_gate(exit_path: &Path) -> Result<(), String> {
    crate::private_storage::write(&memory_gate_path(exit_path), b"")
        .map_err(|error| format!("memory cap launch gate failed: {error}"))
}

pub(crate) fn powershell_payload(command: &str, fallback_marker: Option<&Path>) -> String {
    // PowerShell holds objects back for a moment to work out their columns, and
    // everything after them, too. An `exit` or an error throws away what still
    // waits, so AFT owns the last step of the output and always ends it first.
    // Invoke-Expression can report success after a command-not-found error.
    // Catch invocation errors even if an earlier native command set LASTEXITCODE.
    // When cmd cannot safely host the invocation, preserve the original direct
    // wrapper's normal-return marker instead of starting PowerShell twice.
    let marker = fallback_marker.map(|path| format!(concat!(
        "$exitPath = {path}; $tmpPath = $exitPath + '.tmp.' + $PID; ",
        "[IO.File]::WriteAllText($tmpPath, [string]$code); ",
        "if ([IO.File]::Exists($exitPath)) {{ ",
        "[IO.File]::Replace($tmpPath, $exitPath, [System.Management.Automation.Language.NullString]::Value) ",
        "}} else {{ [IO.File]::Move($tmpPath, $exitPath) }}; ",
    ), path=powershell_single_quote(&path.display().to_string()))).unwrap_or_default();
    format!(
        concat!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); ",
            "$OutputEncoding = [Console]::OutputEncoding; ",
            "$global:LASTEXITCODE = $null; $aftError = $null; ",
            "$aftOut = {{ Out-Default }}.GetSteppablePipeline(); $aftOut.Begin($true); ",
            "try {{ Invoke-Expression {command} | & {{ process {{ $aftOut.Process($_) }} }}; ",
            "$success = $?; $nativeCode = $global:LASTEXITCODE; ",
            "if ($null -ne $nativeCode) {{ $code = [int]$nativeCode }} ",
            "elseif ($success) {{ $code = 0 }} else {{ $code = 1 }} ",
            "}} catch {{ $aftError = $_.ToString(); $code = 1 }} ",
            "finally {{ $aftOut.End() }}; ",
            "if ($null -ne $aftError) {{ [Console]::Error.WriteLine($aftError) }}; ",
            "{marker}exit $code"
        ),
        command = powershell_single_quote(command),
        marker = marker
    )
}

/// The shell plan shared by the Windows permission scan and the unsandboxed launchers.
/// Keep only the preferred shell: permission checked in one grammar cannot
/// authorize launch in another if the preferred executable is missing.
pub(crate) fn bash_tool_candidates(shell: crate::bash_background::BashShell) -> Vec<WindowsShell> {
    bash_tool_candidates_with(shell, shell_candidates)
}

pub(crate) fn bash_tool_candidates_with(
    shell: crate::bash_background::BashShell,
    resolve: impl FnOnce() -> Vec<WindowsShell>,
) -> Vec<WindowsShell> {
    if shell.is_powershell() {
        vec![WindowsShell::Pwsh]
    } else {
        resolve().into_iter().next().into_iter().collect()
    }
}

/// All Windows shells that the PATH probe believes are reachable, returned
/// in priority order. Always non-empty on Windows because cmd.exe is the
/// floor. Order:
///
///   1. `$SHELL`, if it resolves to a recognized POSIX shell.
///   2. Git for Windows' bundled `bash.exe`.
///   3. `pwsh.exe`.
///   4. `powershell.exe`.
///   5. `cmd.exe`.
///
/// Remembered until the search path changes, also when Git Bash was not found,
/// so a slow or broken Git is not run for each command. Within one call
/// ([`same_shell_for_call`]) scanning and launching see the same preference.
pub(crate) fn shell_candidates() -> Vec<WindowsShell> {
    static FOUND: chosen::Remembered<Vec<WindowsShell>> = chosen::Remembered::new();
    let find = || {
        Ok::<_, std::convert::Infallible>(shell_candidates_with(
            |binary| crate::effective_path::which_installed(binary).ok(),
            || std::env::var_os("SHELL").map(PathBuf::from),
        ))
    };
    let Ok(shells) = chosen::for_call(
        |call| &mut call.usual,
        || FOUND.get(|shells| best_so_far(&shells[0]), find),
    );
    shells
}

/// Whether nothing better than `shell` has been installed. A Store app, such as
/// PowerShell 7 from `winget`, comes into a folder that is on the search path
/// already, so the path alone doesn't tell.
fn best_so_far(shell: &WindowsShell) -> bool {
    !matches!(shell, WindowsShell::Powershell | WindowsShell::Cmd)
        || crate::effective_path::which_installed("pwsh.exe").is_err()
}

pub(crate) fn shell_candidates_with<W, S>(which_for: W, shell_env: S) -> Vec<WindowsShell>
where
    W: Fn(&str) -> Option<PathBuf>,
    S: FnOnce() -> Option<PathBuf>,
{
    shell_candidates_with_git(
        which_for,
        shell_env,
        || std::env::var_os("GIT_INSTALL_ROOT").map(PathBuf::from),
        git_bash::exec_path,
    )
}

/// Keep the executable, environment, and Git probe inputs injectable so shell
/// precedence can be tested without depending on the machine's installed shells.
fn shell_candidates_with_git(
    which_for: impl Fn(&str) -> Option<PathBuf>,
    shell_env: impl FnOnce() -> Option<PathBuf>,
    git_install_root: impl FnOnce() -> Option<PathBuf>,
    git_exec_path: impl FnOnce(&Path) -> Result<PathBuf, &'static str>,
) -> Vec<WindowsShell> {
    let mut candidates: Vec<WindowsShell> = Vec::with_capacity(5);

    // 1. $SHELL env var — typically points at git-bash on Windows dev
    //    setups (`/c/Program Files/Git/bin/bash.exe` style or a normal
    //    Windows path). Mirrors OpenCode's preferred() resolution.
    //    Only honored when the named binary is recognized as POSIX
    //    (bash/sh/zsh/ksh/dash) — we don't want SHELL=cmd.exe pinning us
    //    to cmd when the user already gets cmd as the floor candidate.
    if let Some(shell_path) = shell_env() {
        if let Some(resolved) = resolve_user_shell(&shell_path, &which_for) {
            crate::slog_info!(
                "bash candidate: $SHELL = {} (POSIX, invoked as -c)",
                resolved.display()
            );
            candidates.push(WindowsShell::Posix(resolved));
        }
    }

    // 2. Look for Git Bash when $SHELL did not resolve to a POSIX shell. Do not
    // search PATH for bash.exe: it can resolve to the Windows Subsystem for
    // Linux launcher instead.
    let mut git_without_bash = None;
    if candidates.is_empty() {
        let git = which_for("git.exe").or_else(|| which_for("git"));
        match git_bash::locate(git.as_deref(), git_install_root, git_exec_path) {
            Ok(Some(bash)) => {
                crate::slog_info!(
                    "bash candidate: auto-detected Git Bash at {} (POSIX, invoked as -c)",
                    bash.display()
                );
                candidates.push(WindowsShell::Posix(bash));
            }
            Ok(None) => {}
            Err(reason) => git_without_bash = git.map(|git| (git, reason)),
        }
    }

    // 3-4. PowerShell variants.
    if which_for("pwsh.exe").is_some() {
        crate::slog_info!("bash candidate after POSIX shells: pwsh.exe (PowerShell 7+)");
        candidates.push(WindowsShell::Pwsh);
    }
    if which_for("powershell.exe").is_some() {
        crate::slog_info!(
            "bash candidate after POSIX shells: powershell.exe (Windows PowerShell 5.1)"
        );
        candidates.push(WindowsShell::Powershell);
    }

    // 5. cmd.exe is always added as the floor, regardless of PATH probe
    //    result. It lives in a Windows search-path location that PATH
    //    inheritance issues, ASR rules, and sandboxing generally cannot
    // remove. This gives the resolver a default when it finds no other shell.
    candidates.push(WindowsShell::Cmd);

    if let Some((git, reason)) = git_without_bash {
        crate::slog_warn!(
            "Git was found at {}, but AFT could not locate Git Bash beside Git, under GIT_INSTALL_ROOT, or via git --exec-path ({}). Bash commands will use {}.",
            git.display(),
            reason,
            candidates[0].binary()
        );
    } else if candidates.len() == 1 {
        crate::slog_warn!(
            "No bash, PowerShell, or git-bash is reachable from this \
         aft process — using cmd.exe only. This can occur even when \
         PowerShell is installed if PATH inheritance is restricted, \
         antivirus / AppLocker / Defender ASR rules block PowerShell as a \
         child process, or you're on a stripped Windows SKU. Bash-style \
         commands using && and || still work; PowerShell-only cmdlets and \
         POSIX-only commands will not. Details: \
         https://github.com/cortexkit/aft/issues/27"
        );
    }
    candidates
}

/// Resolve a `$SHELL` value into an absolute path to a POSIX shell binary,
/// or `None` if the value is unusable on Windows. Handles three input
/// shapes that show up in the wild:
///
///   - Full Windows path: `C:\Program Files\Git\bin\bash.exe`
///   - MSYS/git-bash style: `/c/Program Files/Git/bin/bash.exe` or `/usr/bin/bash`
///   - Bare name: `bash` or `bash.exe` (resolve via `which`)
///
/// Returns `None` if the resolved binary's filename isn't in `POSIX_NAMES`,
/// so that someone with `SHELL=cmd.exe` doesn't accidentally pin us to a
/// `Posix(cmd.exe)` invocation that breaks the `-c` contract.
fn resolve_user_shell<W>(raw: &Path, which_for: &W) -> Option<PathBuf>
where
    W: Fn(&str) -> Option<PathBuf>,
{
    // Convert MSYS-style /c/foo/bar paths to C:\foo\bar so std::fs::metadata
    // and Command::new can find them. Pure Windows paths and POSIX paths on
    // a MSYS root pass through with /-to-\ normalization.
    let resolved = normalize_shell_path(raw);

    // If the (possibly-normalized) path is absolute and exists on disk,
    // use it as-is. Otherwise treat it as a bare name and try PATH lookup.
    let candidate = if resolved.is_absolute() && resolved.exists() {
        resolved
    } else {
        let name = resolved.file_name()?.to_str()?.to_string();
        which_for(&name)?
    };

    if !is_posix_shell_name(&candidate) {
        crate::slog_info!(
            "Ignoring $SHELL at {}: not a recognized POSIX shell. Checking for Git Bash next.",
            candidate.display()
        );
        return None;
    }
    Some(candidate)
}

/// Normalize an MSYS / git-bash POSIX path to a Windows path, leaving
/// already-Windows paths and bare names alone. This mirrors the relevant
/// subset of OpenCode's `windowsPath()` for `$SHELL` values.
fn normalize_shell_path(raw: &Path) -> PathBuf {
    let s = raw.to_string_lossy();

    // MSYS drive-letter form: /c/Foo/Bar  ->  C:\Foo\Bar
    if let Some(rest) = s.strip_prefix('/') {
        if let Some((drive, after)) = rest.split_once('/') {
            if drive.len() == 1
                && drive
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                let drive_upper = drive.to_uppercase();
                let win = format!("{}:\\{}", drive_upper, after.replace('/', "\\"));
                return PathBuf::from(win);
            }
        }
    }

    PathBuf::from(s.as_ref())
}

/// True when the file name (without extension) is in `POSIX_NAMES`.
fn is_posix_shell_name(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    POSIX_NAMES.iter().any(|name| *name == stem)
}

enum Attempt<E> {
    Next(E),
    Stop(E),
}

fn spawn_candidates<C, E>(
    candidates: &[WindowsShell],
    mut spawn: impl FnMut(&WindowsShell) -> Result<C, Attempt<E>>,
) -> Result<(C, usize), CandidateFailure<E>> {
    let mut last = None;
    for (index, shell) in candidates.iter().enumerate() {
        match spawn(shell) {
            Ok(child) => return Ok((child, index)),
            Err(Attempt::Next(error)) => last = Some((index, error)),
            Err(Attempt::Stop(error)) => return Err(CandidateFailure::Stopped { index, error }),
        }
    }
    Err(CandidateFailure::Exhausted { last })
}

pub(crate) fn spawn_piped_candidates<C>(
    candidates: &[WindowsShell],
    mut spawn: impl FnMut(&WindowsShell, bool) -> Result<C, PipedAttemptError>,
) -> Result<(C, usize, bool), CandidateFailure<PipedAttemptError>> {
    spawn_candidates(candidates, |shell| {
        for breakaway in [true, false] {
            match spawn(shell, breakaway) {
                Ok(child) => return Ok((child, !breakaway)),
                Err(PipedAttemptError::Spawn(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(Attempt::Next(PipedAttemptError::Spawn(error)));
                }
                Err(PipedAttemptError::Spawn(error))
                    if breakaway && error.raw_os_error() == Some(5) =>
                {
                    // A restrictive Job Object can reject breakaway even though
                    // this shell exists. Retry the same shell without that flag.
                    continue;
                }
                Err(error) => return Err(Attempt::Stop(error)),
            }
        }
        unreachable!("the without-breakaway attempt always returns")
    })
    .map(|((child, without_breakaway), index)| (child, index, without_breakaway))
}

pub(crate) enum PtyAttemptError {
    Wrapper(String),
    Spawn(String),
    Refused(String),
}

impl From<String> for PtyAttemptError {
    fn from(error: String) -> Self {
        Self::Spawn(error)
    }
}

pub(crate) fn spawn_pty_candidates<C>(
    candidates: &[WindowsShell],
    mut spawn: impl FnMut(&WindowsShell) -> Result<C, PtyAttemptError>,
) -> Result<(C, usize), CandidateFailure<String>> {
    spawn_candidates(candidates, |shell| match spawn(shell) {
        Ok(child) => Ok(child),
        Err(PtyAttemptError::Wrapper(error)) => Err(Attempt::Next(error)),
        Err(PtyAttemptError::Refused(error)) => Err(Attempt::Stop(error)),
        Err(PtyAttemptError::Spawn(error)) => {
            let message = format!("{shell:?}: {error}");
            // portable-pty reports Windows launch failures as text. Preserve
            // its existing missing-shell policy, separately from piped I/O errors.
            if message.contains("NotFound") || message.contains("not recognized") {
                Err(Attempt::Next(message))
            } else {
                Err(Attempt::Stop(message))
            }
        }
    })
}

fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A Git Bash command that looks for programs in `entry` before its own folders.
/// It adds no line, so line numbers in the shell's messages stay right.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn with_first_path_entry(command: &str, entry: &str) -> String {
    format!("PATH={}:\"$PATH\"; {command}", posix_single_quote(entry))
}

/// Single-quote a value for POSIX `sh -c`, escaping inner single quotes via
/// the standard `'\''` close-and-reopen idiom. Used by the bg-bash wrapper
/// for [`WindowsShell::Posix`] (git-bash) and matches the Unix wrapper's
/// quoting contract.
#[cfg_attr(not(windows), allow(dead_code))]
fn posix_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// Used by the cmd wrapper, which is tested on all platforms.
#[cfg_attr(not(windows), allow(dead_code))]
fn cmd_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Quote a literal path for a line of a `.bat` file. Batch files expand `%`
/// even inside quotes, so a literal percent sign must be written as `%%`.
fn batch_quote(value: &str) -> String {
    cmd_quote(value).replace('%', "%%")
}

#[cfg(test)]
mod tests {
    #[test]
    fn production_notfound_retry_skips_breakaway_and_advances_candidate() {
        let candidates = [super::WindowsShell::Pwsh, super::WindowsShell::Powershell];
        let mut attempts = Vec::new();
        let (child, index, without) =
            super::spawn_piped_candidates(&candidates, |shell, breakaway| {
                attempts.push((shell.clone(), breakaway));
                if matches!(shell, super::WindowsShell::Pwsh) {
                    Err(super::PipedAttemptError::Spawn(
                        std::io::ErrorKind::NotFound.into(),
                    ))
                } else {
                    Ok(7)
                }
            })
            .unwrap();
        assert_eq!((child, index, without), (7, 1, false));
        assert_eq!(
            attempts,
            vec![
                (super::WindowsShell::Pwsh, true),
                (super::WindowsShell::Powershell, true)
            ]
        );
    }

    #[test]
    fn production_breakaway_denial_retries_only_the_same_shell() {
        let candidates = [super::WindowsShell::Pwsh, super::WindowsShell::Cmd];
        let mut attempts = Vec::new();
        let (_, index, without) = super::spawn_piped_candidates(&candidates, |shell, breakaway| {
            attempts.push((shell.clone(), breakaway));
            if breakaway {
                Err(super::PipedAttemptError::Spawn(
                    std::io::Error::from_raw_os_error(5),
                ))
            } else {
                Ok(7)
            }
        })
        .unwrap();
        assert_eq!((index, without), (0, true));
        assert_eq!(
            attempts,
            vec![
                (super::WindowsShell::Pwsh, true),
                (super::WindowsShell::Pwsh, false)
            ]
        );
    }

    #[test]
    fn production_nonmissing_error_after_breakaway_stops_candidates() {
        let candidates = [super::WindowsShell::Pwsh, super::WindowsShell::Cmd];
        let mut count = 0;
        let result: Result<((), usize, bool), _> =
            super::spawn_piped_candidates(&candidates, |_, breakaway| {
                count += 1;
                Err(super::PipedAttemptError::Spawn(if breakaway {
                    std::io::Error::from_raw_os_error(5)
                } else {
                    std::io::ErrorKind::PermissionDenied.into()
                }))
            });
        assert!(matches!(
            result,
            Err(super::CandidateFailure::Stopped { index: 0, .. })
        ));
        assert_eq!(count, 2);
    }

    #[test]
    fn production_pty_wrapper_and_missing_shell_failures_advance() {
        let candidates = [
            super::WindowsShell::Pwsh,
            super::WindowsShell::Powershell,
            super::WindowsShell::Cmd,
        ];
        let mut count = 0;
        let (child, index) = super::spawn_pty_candidates(&candidates, |shell| {
            count += 1;
            match shell {
                super::WindowsShell::Pwsh => Err(super::PtyAttemptError::Wrapper(
                    "write wrapper failed".into(),
                )),
                super::WindowsShell::Powershell => {
                    Err(super::PtyAttemptError::Spawn("NotFound".into()))
                }
                _ => Ok(7),
            }
        })
        .unwrap();
        assert_eq!((child, index, count), (7, 2, 3));
    }

    #[test]
    fn production_pty_nonmissing_failure_stops_candidates() {
        let candidates = [super::WindowsShell::Pwsh, super::WindowsShell::Cmd];
        let mut count = 0;
        let result: Result<((), usize), _> = super::spawn_pty_candidates(&candidates, |_| {
            count += 1;
            Err(super::PtyAttemptError::Spawn("AccessDenied".into()))
        });
        assert!(matches!(
            result,
            Err(super::CandidateFailure::Stopped { index: 0, .. })
        ));
        assert_eq!(count, 1);
    }
    use super::*;

    #[cfg(windows)]
    fn assert_powershell_wrapper(shell: WindowsShell, command: &str, code: i32, stdout: &str) {
        assert_powershell_wrapper_with_policy(shell, command, code, stdout, "Bypass");
    }

    #[cfg(windows)]
    fn assert_powershell_wrapper_with_policy(
        shell: WindowsShell,
        command: &str,
        code: i32,
        stdout: &str,
        policy: &str,
    ) {
        use std::os::windows::process::CommandExt;
        let Ok(binary) = which::which(shell.binary().as_ref()) else {
            eprintln!("skipping {shell:?}: shell is not installed");
            return;
        };
        let temp = tempfile::Builder::new()
            .prefix("aft %NO_SUCH%!&^' héllo ")
            .tempdir()
            .unwrap();
        // TEMP may use an 8.3 alias while PowerShell reports a long spelling.
        // Request a canonical fixture path; alias handling is checked separately
        // by directory identity rather than by presentation strings.
        let cwd = crate::windows_path::normalize_windows_path(
            &std::fs::canonicalize(temp.path()).unwrap(),
        );
        let layout = crate::bash_background::windows_waiter::test_task_layout(
            temp.path(),
            "wrapper-test",
            command,
        );
        let paths = &layout.paths;
        let wrapper = paths.dir.join("wrapper.ps1");
        let marker = paths.exit.clone();
        crate::private_storage::write(&marker, b"").unwrap();
        shell.write_wrapper(command, &marker, &wrapper).unwrap();
        let mut args = vec![std::ffi::OsString::from("-ExecutionPolicy"), policy.into()];
        args.extend(
            shell
                .wrapper_file_args(&wrapper)
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        let waiter = crate::bash_background::windows_waiter::wrap(
            binary.as_os_str(),
            &args,
            paths,
            &cwd,
            &std::collections::HashMap::new(),
            false,
            false,
        )
        .unwrap()
        .expect("native cmd waiter available");
        let output = Command::new(waiter.program)
            .args(waiter.args)
            .env(waiter.environment.0, waiter.environment.1)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .env("PATHEXT", ".COM;.EXE;.BAT;.CMD")
            .env("AFT_EXIT_TEST_VALUE", "héllo ! '")
            .env("AFT_EXPECTED_CWD", &cwd)
            .env("NO_COLOR", "1")
            .env("ERRORLEVEL", "999")
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{shell:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&marker)
                .unwrap_or_else(|error| panic!(
                    "{shell:?} command={command:?}: missing exit marker {marker:?}: {error}"
                ))
                .trim(),
            code.to_string()
        );
        assert_eq!(
            // PowerShell 5.1 and 7 pad tables differently.
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim_end)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            stdout
        );
        if command.contains("aft_missing_command_7961") {
            assert!(String::from_utf8_lossy(&output.stderr).contains("aft_missing_command_7961"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_wrappers_preserve_exit_under_restrictive_process_policies() {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            for policy in ["Restricted", "AllSigned"] {
                assert_powershell_wrapper_with_policy(
                    shell.clone(),
                    "Write-Output $env:PSExecutionPolicyPreference; exit 3",
                    3,
                    policy,
                    policy,
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_wrappers_preserve_command_environment_and_workdir() {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            assert_powershell_wrapper(
                shell,
                "Write-Output $env:AFT_EXIT_TEST_VALUE; Write-Output (((Get-Location).Path -eq $env:AFT_EXPECTED_CWD) -and ([Environment]::CurrentDirectory -eq $env:AFT_EXPECTED_CWD)); Write-Output $args.Count; Write-Output ($null -eq $LASTEXITCODE); exit 3",
                3,
                "héllo ! '\nTrue\n0\nTrue",
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_waiter_preserves_complete_environment() {
        use std::os::windows::process::CommandExt;
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let temp = tempfile::tempdir().unwrap();
            let layout = crate::bash_background::windows_waiter::test_task_layout(
                temp.path(),
                "environment",
                "environment",
            );
            let paths = &layout.paths;
            let wrapper = paths.dir.join("wrapper.ps1");
            let command = "[Environment]::GetEnvironmentVariables().GetEnumerator() | Sort-Object Key | ForEach-Object { Write-Output ($_.Key + '=' + $_.Value) }; exit 0";
            shell.write_wrapper(command, &paths.exit, &wrapper).unwrap();
            let binary = which::which(shell.binary().as_ref()).unwrap();
            let mut args = vec![
                std::ffi::OsString::from("-ExecutionPolicy"),
                "Bypass".into(),
            ];
            args.extend(
                shell
                    .wrapper_file_args(&wrapper)
                    .into_iter()
                    .map(std::ffi::OsString::from),
            );
            let occupied = format!(
                "__AFT_WAITER_{}",
                paths.task_id.replace('-', "_").to_ascii_uppercase()
            )
            .to_ascii_lowercase();
            let request_environment =
                std::collections::HashMap::from([(occupied.clone(), "user value".into())]);
            let waiter = crate::bash_background::windows_waiter::wrap(
                binary.as_os_str(),
                &args,
                paths,
                temp.path(),
                &request_environment,
                false,
                false,
            )
            .unwrap()
            .unwrap();
            let mut direct = Command::new(binary);
            direct.args(&args);
            let mut waited = Command::new(waiter.program);
            waited
                .args(waiter.args)
                .env(waiter.environment.0, waiter.environment.1);
            for process in [&mut direct, &mut waited] {
                process
                    .current_dir(temp.path())
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .env("ERRORLEVEL", "999")
                    .env(&occupied, "user value")
                    .env("AFT_ENV_VALUE", "héllo ! %VALUE% ^ & '");
            }
            let direct = direct.output().unwrap();
            let waited = waited.output().unwrap();
            assert_eq!(direct.status.code(), Some(0));
            assert_eq!(waited.status.code(), Some(0));
            // Windows environment names are case-insensitive. Compare values
            // in memory: environment values must not be printed into a
            // failure log, where inherited credentials could otherwise escape.
            let parse = |bytes: &[u8]| {
                String::from_utf8_lossy(bytes)
                    .lines()
                    .filter_map(|line| {
                        line.split_once('=')
                            .map(|(key, value)| (key.to_ascii_uppercase(), value.to_owned()))
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let expected = parse(&direct.stdout);
            let actual = parse(&waited.stdout);
            let different_keys = expected
                .keys()
                .chain(actual.keys())
                .filter(|key| expected.get(*key) != actual.get(*key))
                .cloned()
                .collect::<std::collections::BTreeSet<_>>();
            assert!(
                expected == actual,
                "{shell:?}: waiter changed environment keys {different_keys:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_waiter_preserves_long_environment_values() {
        use sha2::{Digest, Sha256};
        use std::collections::HashMap;
        use std::ffi::OsString;
        use std::os::windows::process::CommandExt;

        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let path_prefix = std::env::join_paths([
            system.join("System32"),
            system.join("System32/WindowsPowerShell/v1.0"),
        ])
        .unwrap()
        .into_string()
        .unwrap();
        let mut long_path = path_prefix + ";";
        long_path.push_str(&"Z".repeat(9000 - long_path.len()));
        let mut cases = vec![("MASON_LONG_ENV_VALUE", "normal".to_string())];
        for length in [8191, 8192, 16000, 32000] {
            cases.push(("MASON_LONG_ENV_VALUE", "a".repeat(length)));
        }
        cases.push(("MASON_LONG_ENV_VALUE", "λ".repeat(16000)));
        cases.push(("PATH", long_path));

        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let binary =
                which::which(shell.binary().as_ref()).expect("native PowerShell installed");
            let temp = tempfile::tempdir().unwrap();
            for (key, value) in &cases {
                let command = format!("$v=[Environment]::GetEnvironmentVariable('{key}'); $h=[Security.Cryptography.SHA256]::Create(); Write-Output (([string]$v.Length) + ':' + [BitConverter]::ToString($h.ComputeHash([Text.Encoding]::UTF8.GetBytes($v))).Replace('-','').ToLowerInvariant()); exit 0");
                let layout = crate::bash_background::windows_waiter::test_task_layout(
                    temp.path(),
                    "long-environment",
                    &command,
                );
                let paths = &layout.paths;
                let wrapper = paths.dir.join("wrapper.ps1");
                crate::private_storage::write(&paths.exit, b"").unwrap();
                shell
                    .write_wrapper(&command, &paths.exit, &wrapper)
                    .unwrap();
                let mut args = vec![OsString::from("-ExecutionPolicy"), "Bypass".into()];
                args.extend(
                    shell
                        .wrapper_file_args(&wrapper)
                        .into_iter()
                        .map(OsString::from),
                );
                let environment = HashMap::from([(key.to_string(), value.clone())]);
                let waiter = crate::bash_background::windows_waiter::wrap(
                    binary.as_os_str(),
                    &args,
                    paths,
                    temp.path(),
                    &environment,
                    false,
                    false,
                )
                .unwrap()
                .expect("long values must be tested through the cmd waiter, not a direct fallback");
                assert_eq!(
                    Path::new(&waiter.program)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_ascii_lowercase(),
                    "cmd.exe"
                );
                let mut direct = Command::new(&binary);
                direct.args(&args);
                let mut waited = Command::new(waiter.program);
                waited
                    .args(waiter.args)
                    .env(waiter.environment.0, waiter.environment.1);
                for process in [&mut direct, &mut waited] {
                    process
                        .envs(&environment)
                        .current_dir(temp.path())
                        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
                }
                let direct = direct.output().unwrap();
                let waited = waited.output().unwrap();
                assert_eq!(direct.status.code(), Some(0), "{shell:?} direct {key}");
                assert_eq!(waited.status.code(), Some(0), "{shell:?} cmd {key}");
                assert!(
                    waited.stderr == direct.stderr,
                    "{shell:?}: cmd added an environment-probe diagnostic"
                );
                let expected = if *key == "PATH" {
                    // PowerShell can add its installation directory to PATH.
                    // The direct host is the baseline for that normalization.
                    let observed = String::from_utf8_lossy(&direct.stdout).trim().to_owned();
                    assert!(
                        observed
                            .split(':')
                            .next()
                            .unwrap()
                            .parse::<usize>()
                            .unwrap()
                            >= 9000
                    );
                    observed
                } else {
                    format!(
                        "{}:{:x}",
                        value.encode_utf16().count(),
                        Sha256::digest(value.as_bytes())
                    )
                };
                assert_eq!(
                    String::from_utf8_lossy(&direct.stdout).trim(),
                    expected,
                    "{shell:?} direct {key}"
                );
                assert_eq!(
                    String::from_utf8_lossy(&waited.stdout).trim(),
                    expected,
                    "{shell:?} cmd {key}"
                );
                assert_eq!(std::fs::read_to_string(&paths.exit).unwrap().trim(), "0");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_waiter_preserves_directory_identity_for_short_paths() {
        use std::collections::HashMap;
        use std::ffi::OsString;
        use std::os::windows::{
            ffi::{OsStrExt, OsStringExt},
            process::CommandExt,
        };
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let temp = tempfile::Builder::new()
            .prefix("aft directory spelling long name ")
            .tempdir()
            .unwrap();
        let long = crate::windows_path::normalize_windows_path(
            &std::fs::canonicalize(temp.path()).unwrap(),
        );
        let wide: Vec<u16> = long.as_os_str().encode_wide().chain(Some(0)).collect();
        let required = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        assert_ne!(
            required,
            0,
            "short-path query: {}",
            std::io::Error::last_os_error()
        );
        let mut buffer = vec![0u16; required as usize];
        let length = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), required) };
        assert!(length > 0 && length < required);
        let short = PathBuf::from(OsString::from_wide(&buffer[..length as usize]));
        let (directory, expected_identity) = crate::file_identity::metadata(&long).unwrap();
        assert!(directory.is_dir());
        assert!(matches!(
            expected_identity,
            crate::file_identity::FileIdentity::Known { .. }
        ));
        println!(
            "CWD_ALIAS long={} short={} distinct={}",
            long.display(),
            short.display(),
            long != short
        );

        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let binary = which::which(shell.binary().as_ref()).unwrap();
            for cwd in [&long, &short] {
                let command = "Write-Output ('version:' + $PSVersionTable.PSVersion); Write-Output ('expected:' + $env:AFT_CWD_PROBE); Write-Output ('native:' + [Environment]::CurrentDirectory); Write-Output ('powershell:' + (Get-Location).Path); Write-Output ('literal:' + (((Get-Location).Path -eq $env:AFT_CWD_PROBE) -and ([Environment]::CurrentDirectory -eq $env:AFT_CWD_PROBE))); exit 0";
                let layout = crate::bash_background::windows_waiter::test_task_layout(
                    temp.path(),
                    "cwd-alias",
                    command,
                );
                let paths = &layout.paths;
                let wrapper = paths.dir.join("wrapper.ps1");
                crate::private_storage::write(&paths.exit, b"").unwrap();
                shell.write_wrapper(command, &paths.exit, &wrapper).unwrap();
                let mut args = vec![OsString::from("-ExecutionPolicy"), "Bypass".into()];
                args.extend(
                    shell
                        .wrapper_file_args(&wrapper)
                        .into_iter()
                        .map(OsString::from),
                );
                let waiter = crate::bash_background::windows_waiter::wrap(
                    binary.as_os_str(),
                    &args,
                    paths,
                    cwd,
                    &HashMap::new(),
                    false,
                    false,
                )
                .unwrap()
                .unwrap();
                let mut direct = Command::new(&binary);
                direct.args(&args);
                let mut waited = Command::new(waiter.program);
                waited
                    .args(waiter.args)
                    .env(waiter.environment.0, waiter.environment.1);
                for (route, process) in [("direct", &mut direct), ("cmd", &mut waited)] {
                    let output = process
                        .current_dir(cwd)
                        .env("AFT_CWD_PROBE", cwd)
                        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                        .output()
                        .unwrap();
                    assert_eq!(output.status.code(), Some(0), "{shell:?} {route}");
                    let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
                    println!(
                        "CWD_PROBE shell={shell:?} route={route} requested={} output={text:?}",
                        cwd.display()
                    );
                    for prefix in ["native:", "powershell:"] {
                        let actual = text
                            .lines()
                            .find_map(|line| line.strip_prefix(prefix))
                            .unwrap();
                        let (metadata, identity) =
                            crate::file_identity::metadata(Path::new(actual)).unwrap();
                        assert!(metadata.is_dir());
                        assert_eq!(
                            identity, expected_identity,
                            "{shell:?} {route} {prefix} named another directory"
                        );
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_wrappers_keep_large_commands_off_the_command_line() {
        let command = format!("#{}\nWrite-Output héllo; exit 3", "x".repeat(40_000));
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            assert_powershell_wrapper(shell, &command, 3, "héllo");
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_wrappers_preserve_script_exit_status() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("command.ps1");
        crate::private_storage::write(&script, b"Write-Output from-script; exit 1").unwrap();
        let command = format!(
            "& {}",
            powershell_single_quote(&script.display().to_string())
        );
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            assert_powershell_wrapper(shell, &command, 1, "from-script");
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_direct_fallback_keeps_original_exit_semantics() {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let temp = tempfile::tempdir().unwrap();
            let marker = temp.path().join("exit");
            for (command, expected_code, expected_marker) in
                [("cmd.exe /D /C exit /B 5", 5, "5"), ("exit 3", 3, "")]
            {
                crate::private_storage::write(&marker, b"").unwrap();
                let script = powershell_payload(command, Some(&marker));
                assert!(!script.contains("-EncodedCommand"));
                let output = Command::new(shell.binary().as_ref())
                    .args(shell.args(&script))
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), expected_marker);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_waiter_startup_time() {
        use std::os::windows::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let binary =
                which::which(shell.binary().as_ref()).expect("native PowerShell installed");
            let layout = crate::bash_background::windows_waiter::test_task_layout(
                temp.path(),
                "timing",
                "exit 3",
            );
            let paths = &layout.paths;
            let wrapper = paths.dir.join("wrapper.ps1");
            crate::private_storage::write(&paths.exit, b"").unwrap();
            shell
                .write_wrapper(
                    "Write-Output $PSVersionTable.PSVersion.ToString(); exit 3",
                    &paths.exit,
                    &wrapper,
                )
                .unwrap();
            let mut direct_args = vec![
                std::ffi::OsString::from("-ExecutionPolicy"),
                "Bypass".into(),
            ];
            direct_args.extend(
                shell
                    .wrapper_file_args(&wrapper)
                    .into_iter()
                    .map(std::ffi::OsString::from),
            );
            let waiter = crate::bash_background::windows_waiter::wrap(
                binary.as_os_str(),
                &direct_args,
                paths,
                temp.path(),
                &std::collections::HashMap::new(),
                false,
                false,
            )
            .unwrap()
            .expect("native cmd waiter available");
            let mut direct_samples = Vec::new();
            let mut waiter_samples = Vec::new();
            for _ in 0..5 {
                // Each benchmark iteration resets the empty placeholder rather
                // than reusing a result published by an earlier iteration.
                crate::private_storage::write(&paths.exit, b"").unwrap();
                let start = std::time::Instant::now();
                let direct = Command::new(&binary)
                    .args(&direct_args)
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .output()
                    .unwrap();
                direct_samples.push(start.elapsed().as_micros());
                assert_eq!(direct.status.code(), Some(3), "{direct:?}");
                let start = std::time::Instant::now();
                let waited = Command::new(&waiter.program)
                    .args(&waiter.args)
                    .env(&waiter.environment.0, &waiter.environment.1)
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .output()
                    .unwrap();
                waiter_samples.push(start.elapsed().as_micros());
                assert_eq!(waited.status.code(), Some(3), "{waited:?}");
                assert_eq!(direct.stdout, waited.stdout);
                assert!(String::from_utf8_lossy(&direct.stdout).starts_with(
                    if matches!(shell, WindowsShell::Pwsh) {
                        "7."
                    } else {
                        "5.1."
                    }
                ));
                assert_eq!(direct.stderr, waited.stderr);
                assert_eq!(std::fs::read_to_string(&paths.exit).unwrap().trim(), "3");
            }
            direct_samples.sort_unstable();
            waiter_samples.sort_unstable();
            println!("POWERSHELL_WAITER_STARTUP shell={shell:?} direct_median_us={} waiter_median_us={} added_us={} direct_samples_us={direct_samples:?} waiter_samples_us={waiter_samples:?}", direct_samples[2], waiter_samples[2], waiter_samples[2] as i128 - direct_samples[2] as i128);
        }
    }

    #[cfg(windows)]
    #[test]
    fn pwsh_wrapper_preserves_explicit_exit_marker() {
        for (command, code, stdout) in [
            ("exit 3", 3, ""),
            ("Write-Output hi; exit 3", 3, "hi"),
            ("exit 0", 0, ""),
            ("cmd.exe /D /C exit /B 5", 5, ""),
            ("throw 'boom'", 1, ""),
        ] {
            assert_powershell_wrapper(WindowsShell::Pwsh, command, code, stdout);
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_5_wrapper_preserves_explicit_exit_marker() {
        for (command, code, stdout) in [
            ("exit 3", 3, ""),
            ("Write-Output hi; exit 3", 3, "hi"),
            ("exit 0", 0, ""),
            ("cmd.exe /D /C exit /B 5", 5, ""),
            ("throw 'boom'", 1, ""),
        ] {
            assert_powershell_wrapper(WindowsShell::Powershell, command, code, stdout);
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_wrapper_keeps_output_that_waits_for_its_columns() {
        for (command, code) in [
            ("[pscustomobject]@{Name='first'} ; echo later", 0),
            ("[pscustomobject]@{Name='first'} ; echo later; exit 3", 3),
            (
                "[pscustomobject]@{Name='first'} ; echo later; throw 'boom'",
                1,
            ),
            (
                "[pscustomobject]@{Name='first'} ; echo later; aft_missing_command_7961",
                1,
            ),
            (
                "[pscustomobject]@{Name='first'} ; echo later; cmd.exe /D /C exit /B 5",
                5,
            ),
        ] {
            for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
                assert_powershell_wrapper(shell, command, code, "Name\n----\nfirst\nlater");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn pwsh_wrapper_reports_command_not_found() {
        for command in [
            "aft_missing_command_7961",
            "cmd.exe /d /c exit 42; aft_missing_command_7961",
        ] {
            assert_powershell_wrapper(WindowsShell::Pwsh, command, 1, "");
        }
    }

    #[cfg(windows)]
    #[test]
    fn powershell_5_wrapper_reports_command_not_found() {
        for command in [
            "aft_missing_command_7961",
            "cmd.exe /d /c exit 42; aft_missing_command_7961",
        ] {
            assert_powershell_wrapper(WindowsShell::Powershell, command, 1, "");
        }
    }

    #[cfg(windows)]
    #[test]
    fn pwsh_wrapper_preserves_native_output_and_exit_code() {
        assert_powershell_wrapper(
            WindowsShell::Pwsh,
            "cmd.exe /d /c 'echo hello & exit 42'",
            42,
            "hello",
        );
    }

    #[cfg(windows)]
    #[test]
    fn powershell_5_wrapper_preserves_native_output_and_exit_code() {
        assert_powershell_wrapper(
            WindowsShell::Powershell,
            "cmd.exe /d /c 'echo hello & exit 42'",
            42,
            "hello",
        );
    }

    #[test]
    fn cmd_wrapper_keeps_the_command_out_of_batch_parsing() {
        let script = WindowsShell::Cmd
            .wrapper_script("echo %1 & exit 3", Path::new(r"C:\Temp\100%\bash.exit"));
        assert!(!script.contains("echo %1"), "{script}");
        assert!(
            script.contains(&format!("cmd.exe /D /S /C \"!{CMD_WRAPPER_COMMAND_ENV}!\"")),
            "{script}"
        );
        assert!(script.contains(r"C:\Temp\100%%\bash.exit"), "{script}");
        assert!(!script.contains(r"100%\"), "{script}");
        assert_eq!(
            WindowsShell::Cmd.wrapper_environment("echo hi"),
            Some((CMD_WRAPPER_COMMAND_ENV, "echo hi"))
        );
        assert_eq!(WindowsShell::Pwsh.wrapper_environment("echo hi"), None);
    }

    #[test]
    fn cmd_memory_gate_clears_inherited_value_before_reading_input() {
        let bytes = WindowsShell::Cmd
            .memory_gated_wrapper_bytes("echo ran", Path::new(r"C:\Temp\bash.exit"));
        assert!(bytes.starts_with(
            b"@set \"_aft_memory_ready=\"\r\n\
              @set /p _aft_memory_ready=\r\n\
              @if not defined _aft_memory_ready exit /B 125\r\n\
              @if not \"%_aft_memory_ready%\"==\"aft-memory-ready\" exit /B 125\r\n"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn cmd_memory_gate_rejects_eof_with_an_inherited_ready_value() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("wrapper.bat");
        let marker = temp.path().join("bash.exit");
        let shell = WindowsShell::Cmd;
        let command = "echo ran";
        std::fs::write(&wrapper, shell.memory_gated_wrapper_bytes(command, &marker)).unwrap();
        let (key, value) = shell.wrapper_environment(command).unwrap();
        let run = |line: &[u8]| {
            let mut child = Command::new(shell.binary().as_ref())
                .args(shell.wrapper_file_args(&wrapper))
                .env(key, value)
                .env("_aft_memory_ready", "aft-memory-ready")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(line).unwrap();
            child.wait_with_output().unwrap()
        };
        let output = run(b"");
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert!(!marker.exists(), "the command ran after stdin closed");

        let output = run(b"aft-memory-ready\r\n");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(marker.exists(), "a release line did not start the command");
    }

    /// The wrapper must run a command exactly as `cmd /D /S /C <command>`
    /// would: batch-parameter text and unmatched percent signs stay literal,
    /// and an `exit` in the command still lets the wrapper write its marker.
    #[cfg(windows)]
    #[test]
    fn cmd_wrapper_matches_direct_command_semantics_and_writes_marker() {
        use std::process::Command;
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("wrapper.bat");
        let marker = temp.path().join("exit%AFT_TEST_PERCENT%!.txt");
        for command in [
            "echo %1",
            "echo 100%",
            "exit 37",
            "echo caret^^ bang! & echo second",
        ] {
            let _ = std::fs::remove_file(&marker);
            let expected = Command::new("cmd.exe")
                .args(["/D", "/S", "/C", command])
                .env("AFT_TEST_PERCENT", "expanded")
                .output()
                .unwrap();
            std::fs::write(
                &wrapper,
                WindowsShell::Cmd.wrapper_script_bytes(command, &marker),
            )
            .unwrap();
            let (key, value) = WindowsShell::Cmd.wrapper_environment(command).unwrap();
            let actual = Command::new("cmd.exe")
                .args(["/D", "/C"])
                .arg(&wrapper)
                .env(key, value)
                .env("AFT_TEST_PERCENT", "expanded")
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&actual.stdout),
                String::from_utf8_lossy(&expected.stdout),
                "direct command semantics: {command}"
            );
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "status: {command}"
            );
            assert_eq!(
                std::fs::read_to_string(&marker)
                    .unwrap()
                    .trim()
                    .parse::<i32>()
                    .unwrap(),
                expected.status.code().unwrap(),
                "marker: {command}"
            );
        }
    }

    /// Helper: build a `which`-like closure that returns Some for the
    /// listed binaries (mapping each to a synthetic absolute path) and
    /// None for everything else. The synthetic path layout matches a
    /// realistic Git for Windows install when `git.exe` is present,
    /// so [`git_bash::locate`] looks for bash.exe in that install. It isn't
    /// on disk, so none is found there, which is what the no-Posix-via-
    /// auto-detect tests actually want.
    fn fake_which(binaries: Vec<&'static str>) -> impl Fn(&str) -> Option<PathBuf> {
        move |query| {
            if binaries.contains(&query) {
                match query {
                    "git.exe" | "git" => Some(PathBuf::from(r"C:\Program Files\Git\cmd\git.exe")),
                    _ => Some(PathBuf::from(format!(r"C:\fake\{}", query))),
                }
            } else {
                None
            }
        }
    }

    #[test]
    fn wrapper_file_args_are_owned_and_shell_specific() {
        let wrapper = PathBuf::from(r"C:\tmp\owner's ! task.bat");
        assert_eq!(
            WindowsShell::Cmd.wrapper_file_args(&wrapper),
            vec![
                "/D".to_string(),
                "/c".to_string(),
                wrapper.display().to_string()
            ]
        );
        assert_eq!(
            WindowsShell::Pwsh.wrapper_file_args(&wrapper),
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                r"& ([scriptblock]::Create([System.IO.File]::ReadAllText('C:\tmp\owner''s ! task.bat')))".to_string(),
            ]
        );
        assert_eq!(
            WindowsShell::Posix(PathBuf::from(r"C:\Git\bin\bash.exe")).wrapper_file_args(&wrapper),
            vec![wrapper.display().to_string()]
        );
    }

    #[test]
    fn pty_cmd_wrapper_disables_autorun_before_the_wrapper() {
        let wrapper = PathBuf::from(r"C:\tmp\task.bat");
        assert_eq!(
            WindowsShell::Cmd.wrapper_file_args(&wrapper),
            vec![
                "/D".to_string(),
                "/c".to_string(),
                wrapper.display().to_string()
            ]
        );
    }

    // ---------------------------------------------------------------
    // Fix for user report: $SHELL must be respected on Windows so
    // git-bash (and other POSIX shells) can run agent-emitted bash
    // syntax instead of getting routed to PowerShell where escaping
    // breaks. Mirrors OpenCode's behavior.
    // ---------------------------------------------------------------

    #[test]
    fn user_shell_pointing_at_bash_wins_over_powershell() {
        // SHELL=C:\Program Files\Git\bin\bash.exe
        // pwsh.exe also reachable.
        // Expect: Posix(bash.exe) is the first candidate, pwsh second.
        let tmp = tempfile::tempdir().expect("tempdir");
        let bash = tmp.path().join("bash.exe");
        std::fs::write(&bash, b"shebang").unwrap();

        let candidates = shell_candidates_with(fake_which(vec!["pwsh.exe"]), || Some(bash.clone()));

        assert!(matches!(candidates[0], WindowsShell::Posix(_)));
        if let WindowsShell::Posix(p) = &candidates[0] {
            assert_eq!(p, &bash);
        }
        assert_eq!(candidates[1], WindowsShell::Pwsh);
    }

    #[test]
    fn user_shell_pointing_at_non_posix_binary_is_ignored() {
        // SHELL=C:\Windows\System32\cmd.exe — not in POSIX_NAMES, so
        // we should continue to Git Bash and the remaining candidates.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cmd = tmp.path().join("cmd.exe");
        std::fs::write(&cmd, b"").unwrap();

        let candidates = shell_candidates_with_git(
            fake_which(vec!["pwsh.exe"]),
            || Some(cmd),
            || None,
            |_| unreachable!(),
        );

        // No Posix candidate; pwsh wins.
        assert!(!candidates
            .iter()
            .any(|c| matches!(c, WindowsShell::Posix(_))));
        assert_eq!(candidates[0], WindowsShell::Pwsh);
    }

    #[test]
    fn user_shell_msys_drive_letter_path_is_normalized() {
        // SHELL=/c/Program Files/Git/bin/bash.exe — git-bash style.
        // Without normalization this won't exist at all, so the
        // resolver should at least *try* the normalized form before
        // falling through.
        //
        // We can't easily fake an existing file at C:\... in a unit
        // test, so we directly assert the normalization output here.
        let raw = PathBuf::from("/c/Program Files/Git/bin/bash.exe");
        let normalized = normalize_shell_path(&raw);
        assert_eq!(
            normalized,
            PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
        );
    }

    #[test]
    fn user_shell_already_windows_path_passes_through() {
        let raw = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let normalized = normalize_shell_path(&raw);
        assert_eq!(normalized, raw);
    }

    /// Note: this test runs on every platform but uses platform-native
    /// path separators because `Path::file_stem()` only recognizes the
    /// host OS's separator. On macOS/Linux that means a forward-slash
    /// fake path (`/fake/bash`); on Windows the equivalent backslash
    /// path. The production code only runs on Windows where backslash
    /// works correctly, so the test's job is to verify the resolution
    /// flow, not the path syntax.
    #[test]
    fn user_shell_bare_name_resolves_via_which() {
        // SHELL=bash → not absolute → which("bash") returns the fake
        // resolver's path → recognized as POSIX.
        #[cfg(unix)]
        let expected = PathBuf::from("/fake/bash");
        #[cfg(windows)]
        let expected = PathBuf::from(r"C:\fake\bash");

        // Pre-translate the fake_which return so it uses the host's
        // separator. We can't share fake_which here because that helper
        // is hard-coded to Windows-style paths.
        let expected_clone = expected.clone();
        let which_for = move |query: &str| -> Option<PathBuf> {
            if query == "bash" {
                Some(expected_clone.clone())
            } else {
                None
            }
        };

        let candidates = shell_candidates_with(which_for, || Some(PathBuf::from("bash")));
        assert!(
            matches!(&candidates[0], WindowsShell::Posix(p) if p == &expected),
            "expected Posix({}) as first candidate, got {:?}",
            expected.display(),
            candidates
        );
    }

    #[test]
    fn no_user_shell_and_no_git_falls_back_to_pwsh_powershell_cmd() {
        let candidates = shell_candidates_with_git(
            fake_which(vec!["pwsh.exe", "powershell.exe"]),
            || None,
            || None,
            |_| unreachable!(),
        );
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0], WindowsShell::Pwsh);
        assert_eq!(candidates[1], WindowsShell::Powershell);
        assert_eq!(candidates[2], WindowsShell::Cmd);
    }

    #[test]
    fn cmd_is_always_the_floor() {
        // Nothing reachable, no $SHELL — only cmd.exe should be in the list.
        let candidates = shell_candidates_with_git(|_| None, || None, || None, |_| unreachable!());
        assert_eq!(candidates, vec![WindowsShell::Cmd]);
    }

    fn fake_git_for_windows(root: &Path) -> (PathBuf, PathBuf) {
        // Mirror the Git for Windows layout: <root>/cmd/git.exe and
        // <root>/bin/bash.exe.
        std::fs::create_dir_all(root.join("cmd")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let git = root.join("cmd/git.exe");
        std::fs::write(&git, b"git").unwrap();
        let bash = root.join("bin/bash.exe");
        std::fs::write(&bash, b"shebang").unwrap();
        (git, bash)
    }

    #[test]
    fn git_bash_auto_detect_when_shell_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let (git, bash) = fake_git_for_windows(tmp.path());
        let candidates = shell_candidates_with(
            |query| match query {
                "git.exe" | "git" => Some(git.clone()),
                "pwsh.exe" | "powershell.exe" => Some(tmp.path().join(query)),
                _ => None,
            },
            || None,
        );
        assert_eq!(
            candidates,
            vec![
                WindowsShell::Posix(bash),
                WindowsShell::Pwsh,
                WindowsShell::Powershell,
                WindowsShell::Cmd,
            ]
        );
    }

    #[test]
    fn git_bash_skipped_when_user_shell_already_posix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (git, bash) = fake_git_for_windows(tmp.path());

        let candidates = shell_candidates_with(
            |query: &str| match query {
                "git.exe" | "git" => Some(git.clone()),
                _ => None,
            },
            || Some(bash.clone()),
        );

        assert_eq!(
            candidates,
            vec![WindowsShell::Posix(bash), WindowsShell::Cmd]
        );
    }

    #[test]
    fn git_bash_auto_detect_from_nested_git_for_windows_runtime_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, bash) = fake_git_for_windows(tmp.path());
        for layout in [
            "mingw64",
            "ucrt64",
            "clang64",
            "clangarm64",
            "mingw32",
            "usr",
        ] {
            let git_dir = tmp.path().join(layout).join("bin");
            std::fs::create_dir_all(&git_dir).unwrap();
            let git = git_dir.join("git.exe");
            std::fs::write(&git, b"git").unwrap();
            let candidates =
                shell_candidates_with(|name| (name == "git.exe").then(|| git.clone()), || None);
            assert_eq!(
                candidates,
                vec![WindowsShell::Posix(bash.clone()), WindowsShell::Cmd],
                "{layout}/bin/git.exe"
            );
        }
    }

    #[test]
    fn git_bash_uses_install_root_when_git_is_a_shim() {
        let tmp = tempfile::tempdir().unwrap();
        let shim_dir = tmp.path().join("scoop/shims");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let git = shim_dir.join("git.exe");
        std::fs::write(&git, b"shim").unwrap();
        let install = tmp.path().join("scoop/apps/git/current");
        let (_, bash) = fake_git_for_windows(&install);
        for git_on_path in [true, false] {
            let candidates = shell_candidates_with_git(
                |name| match name {
                    "git.exe" if git_on_path => Some(git.clone()),
                    "pwsh.exe" => Some(tmp.path().join(name)),
                    "bash" | "bash.exe" => panic!("searched PATH for Bash"),
                    _ => None,
                },
                || None,
                || Some(install.clone()),
                |_| panic!("probed Git despite finding Bash under GIT_INSTALL_ROOT"),
            );
            assert_eq!(
                candidates,
                vec![
                    WindowsShell::Posix(bash.clone()),
                    WindowsShell::Pwsh,
                    WindowsShell::Cmd
                ]
            );
        }
    }

    #[test]
    fn git_bash_asks_the_git_shim_only_after_both_install_locations_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let shim_dir = tmp.path().join("scoop/shims");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let shim = shim_dir.join("git.exe");
        std::fs::write(&shim, b"shim").unwrap();
        let install = tmp.path().join("elsewhere/Git");
        let (_, bash) = fake_git_for_windows(&install);
        let helpers = install.join("mingw64/libexec/git-core");
        std::fs::create_dir_all(&helpers).unwrap();
        let candidates = shell_candidates_with_git(
            |name| (name == "git.exe").then(|| shim.clone()),
            || None,
            || Some(tmp.path().join("stale-install")),
            |git| {
                assert_eq!(git, shim.as_path());
                Ok(helpers)
            },
        );
        assert_eq!(
            candidates,
            vec![WindowsShell::Posix(bash), WindowsShell::Cmd]
        );

        let (git, bash) = fake_git_for_windows(&tmp.path().join("scoop"));
        let candidates = shell_candidates_with_git(
            |name| (name == "git.exe").then(|| git.clone()),
            || None,
            || panic!("checked GIT_INSTALL_ROOT despite finding Bash beside Git"),
            |_| panic!("probed Git despite finding Bash beside Git"),
        );
        assert_eq!(
            candidates,
            vec![WindowsShell::Posix(bash), WindowsShell::Cmd]
        );
    }

    #[test]
    fn git_bash_auto_detect_does_not_use_bash_exe_on_path_without_bundled_bash() {
        let tmp = tempfile::tempdir().unwrap();
        let (git, bash) = fake_git_for_windows(tmp.path());
        std::fs::remove_file(bash).unwrap();
        let candidates = shell_candidates_with_git(
            |name| match name {
                "git.exe" => Some(git.clone()),
                "bash.exe" | "bash" => panic!("searched PATH for Bash"),
                "pwsh.exe" => Some(tmp.path().join(name)),
                _ => None,
            },
            || None,
            || None,
            |_| Err("git --exec-path timed out"),
        );
        assert_eq!(candidates, vec![WindowsShell::Pwsh, WindowsShell::Cmd]);
    }

    // ---------------------------------------------------------------
    // Spawn-shape tests: Posix(bash) must be invoked as `bash -c <cmd>`
    // exactly the way Unix bash works.
    // ---------------------------------------------------------------

    #[test]
    fn posix_shell_uses_dash_c_invocation() {
        let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let shell = WindowsShell::Posix(bash);
        let args = shell.args("ls -la /tmp");
        assert_eq!(args, vec!["-c", "ls -la /tmp"]);
    }

    #[test]
    fn posix_shell_binary_returns_full_path() {
        let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let shell = WindowsShell::Posix(bash.clone());
        assert_eq!(shell.binary().as_ref(), &bash.display().to_string());
    }

    #[test]
    fn pwsh_args_unchanged() {
        // Regression guard: refactor must not have altered PowerShell
        // arg shape.
        let shell = WindowsShell::Pwsh;
        let args = shell.args("Get-ChildItem");
        assert_eq!(
            args,
            vec![
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "Get-ChildItem"
            ]
        );
    }

    #[test]
    fn cmd_args_unchanged() {
        let shell = WindowsShell::Cmd;
        let args = shell.args("dir");
        assert_eq!(args, vec!["/D", "/C", "dir"]);
    }

    // ---------------------------------------------------------------
    // POSIX wrapper script: bg-bash exit-marker contract for git-bash.
    // ---------------------------------------------------------------

    #[test]
    fn posix_wrapper_writes_exit_marker_atomically() {
        let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let shell = WindowsShell::Posix(bash);
        let script = shell.wrapper_script("echo hi", Path::new(r"C:\Temp\bash.exit"));
        // The child runs the resolved shell directly (bash semantics) and then
        // records its own exit code into the io/ marker via temp-file + rename,
        // so detached tasks whose spawning daemon is gone still report exit.
        assert!(
            script.contains(r"'C:\Program Files\Git\bin\bash.exe' -c 'echo hi'"),
            "wrapper must invoke the resolved shell directly: {script}",
        );
        assert!(
            script.contains(r#"printf '%s' "$?" >"#),
            "wrapper must capture $? for the exit marker: {script}"
        );
        assert!(
            script.contains("bash.exit.tmp") && script.contains("command -p mv "),
            "wrapper must rename the marker without relying on the command's PATH: {script}"
        );
    }

    #[test]
    fn a_first_path_entry_is_quoted_and_adds_no_line() {
        assert_eq!(
            with_first_path_entry("ssh host\nexit 3", "/c/it's here"),
            "PATH='/c/it'\\''s here':\"$PATH\"; ssh host\nexit 3"
        );
    }

    #[test]
    fn posix_wrapper_escapes_embedded_single_quotes() {
        // User command contains a single quote — wrapper must use the
        // standard `'\''` close-and-reopen idiom.
        let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
        let shell = WindowsShell::Posix(bash);
        let script = shell.wrapper_script("echo 'hi'", Path::new(r"C:\Temp\bash.exit"));
        assert!(
            script.contains(r"'echo '\''hi'\'''"),
            "embedded single quote must be escaped: got {script}"
        );
    }

    // ---------------------------------------------------------------
    // is_posix_shell_name: case-insensitive, .exe-tolerant lookup.
    // ---------------------------------------------------------------

    #[test]
    fn is_posix_shell_name_recognizes_known_shells() {
        for name in ["bash", "BASH", "bash.exe", "Bash.Exe", "sh", "zsh.exe"] {
            assert!(
                is_posix_shell_name(Path::new(name)),
                "{name} should be POSIX"
            );
        }
    }

    #[test]
    fn is_posix_shell_name_rejects_non_posix() {
        for name in ["cmd.exe", "powershell.exe", "pwsh.exe", "fish", "nu.exe"] {
            assert!(
                !is_posix_shell_name(Path::new(name)),
                "{name} must NOT be POSIX"
            );
        }
    }
}
