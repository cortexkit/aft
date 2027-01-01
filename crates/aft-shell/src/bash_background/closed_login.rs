//! Recognizes a command whose program found no login because the sandbox
//! closes the person's saved logins.
//!
//! Such a program says that nobody is logged in, and an agent that believes it
//! asks the person to log in again. The sandbox closes the login files at
//! every level except `off` (see `aft_db::login_files`).

use super::persistence::PersistedTask;
use super::sandbox_refusal::Enforced;
use crate::sandbox_spawn::SpawnPlan;
use aft_db::login_files::LoginProgram;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) mod places;
mod program_hints;
pub(super) use program_hints::start_by_name;
pub(crate) use program_hints::DoorHints;
#[cfg(unix)]
pub(crate) use program_hints::ProgramFloor;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use program_hints::ProgramTargetKind;

/// The line that AFT adds to the result of a command that failed this way.
/// `{program}` stands for the program's name.
pub const NOTICE: &str = "AFT's sandbox keeps the person's saved logins closed to this shell, so `{program}` finds none, even if they are logged in.";

/// Follows [`NOTICE`] in a session that can ask to leave the sandbox.
pub const WAY_OUT: &str = "If you need that login, run the command again with escape_sandbox.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscapeAdvice {
    can_ask: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    escape_fallback: Option<EscapeFallback>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EscapeFallback {
    NoArgument,
    UnknownSchema,
}

impl EscapeAdvice {
    pub const fn from_schema(eligible: bool, has_argument: Option<bool>) -> Self {
        Self {
            can_ask: eligible && matches!(has_argument, Some(true)),
            escape_fallback: match (eligible, has_argument) {
                (true, Some(false)) => Some(EscapeFallback::NoArgument),
                (true, None) => Some(EscapeFallback::UnknownSchema),
                _ => None,
            },
        }
    }

    pub fn hint(self, with_argument: &'static str) -> Option<&'static str> {
        if self.can_ask {
            return Some(with_argument);
        }
        match self.escape_fallback? {
            EscapeFallback::NoArgument => Some("If you need it, ask the person to run the command."),
            EscapeFallback::UnknownSchema => Some("The person can allow it for one command; if your shell tool has no `escape_sandbox`, ask them to run it."),
        }
    }

    pub(super) fn explain(self, mut line: String, with_argument: &'static str) -> String {
        if let Some(hint) = self.hint(with_argument) {
            line.push(' ');
            line.push_str(hint);
        }
        line
    }

    pub(super) fn has_argument(self) -> bool {
        self.can_ask
    }

    pub(super) fn for_task(metadata: &PersistedTask) -> Self {
        metadata
            .closed_logins
            .as_ref()
            .map_or_else(Self::default, |closed| closed.escape_advice)
    }
}

/// What the launch of a command decided, for a command whose sandbox closes
/// the saved logins. The command's end reads it, also after a restart of AFT.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedLogins {
    #[serde(flatten)]
    pub escape_advice: EscapeAdvice,
    /// `gh` reads through AFT's own broker for workers, which says itself what
    /// it doesn't serve.
    pub gh_broker: bool,
    /// Git asks for a login with an approval card, and AFT adds a line of its
    /// own when it gets none.
    pub git_cards: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) places: Option<places::AtLaunch>,
}

/// Why a command sees no login, and what the session can do about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)] // Keep reading the program-only object in existing task records.
pub enum MissedLogin {
    ProgramFloor {
        floor_program: String,
        socket: bool,
        by_name: bool,
        #[serde(flatten)]
        escape_advice: EscapeAdvice,
    },
    Program {
        program: LoginProgram,
        #[serde(flatten)]
        escape_advice: EscapeAdvice,
    },
    Place {
        place: String,
        #[serde(flatten)]
        escape_advice: EscapeAdvice,
    },
}

impl MissedLogin {
    pub fn notice(&self) -> String {
        let (line, advice, way_out) = match self {
            Self::ProgramFloor { floor_program, socket, by_name, escape_advice } => {
                return program_hints::notice(floor_program, *socket, *by_name, *escape_advice);
            }
            Self::Program { program, escape_advice } => (NOTICE.replace("{program}", program.name()), escape_advice, WAY_OUT),
            Self::Place { place, escape_advice } => (
                format!("AFT's sandbox keeps {place} closed to this shell, so its files look as if they weren't there."),
                escape_advice,
                "A program that needs them can run with escape_sandbox. Only the person can read the files themselves.",
            ),
        };
        advice.explain(line, way_out)
    }
}

thread_local! {
    static CAN_ASK: std::cell::Cell<(bool, EscapeAdvice)> = std::cell::Cell::default();
}

/// Restores the earlier value when dropped.
#[doc(hidden)]
pub struct CanAskScope((bool, EscapeAdvice));

impl Drop for CanAskScope {
    fn drop(&mut self) {
        CAN_ASK.with(|slot| slot.set(self.0));
    }
}

/// Say whether the session that starts a command on this thread is offered
/// `escape_sandbox`. Without this, it counts as not offered.
#[doc(hidden)]
pub fn can_ask_scope(offered: bool) -> CanAskScope {
    escape_advice_scope(offered, Some(offered))
}

/// Keep the sandbox's restrictions on credential-bearing programs in force
/// on eligible routes, even when the shell schema has no escape argument.
#[doc(hidden)]
pub fn escape_advice_scope(eligible: bool, has_argument: Option<bool>) -> CanAskScope {
    let advice = EscapeAdvice::from_schema(eligible, has_argument);
    CanAskScope(CAN_ASK.with(|slot| slot.replace((eligible, advice))))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn can_ask() -> bool {
    CAN_ASK.with(|slot| slot.get().0)
}

/// Keep what [`find`] needs to know about the launch.
/// `git_cards` says whether Git's approval cards for logins are switched on.
pub(super) fn note_launch(
    metadata: &mut PersistedTask,
    plan: &SpawnPlan,
    env: &HashMap<String, String>,
    git_cards: bool,
    powershell: bool,
    door: Option<&DoorHints>,
) {
    metadata.closed_logins = plan.enforced_level().map(|_| ClosedLogins {
        escape_advice: CAN_ASK.with(|slot| slot.get().1),
        gh_broker: env.contains_key(crate::gh_shim_worker_broker::SOCKET_ENV),
        git_cards,
        places: Some(places::AtLaunch::scan(
            metadata, plan, env, powershell, door,
        )),
    });
}

/// Forget which places the launch closed once the command has ended. The outcome
/// is decided by then, and the list would be most of the saved record.
pub(super) fn drop_program_floor(metadata: &mut PersistedTask) {
    if let Some(places) = metadata
        .closed_logins
        .as_mut()
        .and_then(|closed| closed.places.as_mut())
    {
        places.programs = None;
    }
}

pub(super) fn find_program_floor(
    metadata: &PersistedTask,
    lines: &[String],
    enforced: &Enforced,
) -> Option<MissedLogin> {
    let closed = metadata.closed_logins.as_ref()?;
    closed
        .places
        .as_ref()?
        .programs
        .as_ref()?
        .find(metadata, lines, enforced, closed.escape_advice)
}

/// A literal leading program path bypassed a program-start question.
pub(super) fn leading_program_to_start_by_name(metadata: &PersistedTask) -> Option<&'static str> {
    let word = metadata.command.split_whitespace().next()?;
    let word = word
        .strip_prefix('\'')
        .and_then(|word| word.strip_suffix('\''))
        .or_else(|| {
            word.strip_prefix('"')
                .and_then(|word| word.strip_suffix('"'))
        })
        .unwrap_or(word);
    let (path, name) = word.rsplit_once('/')?;
    if path.contains([
        '\'', '"', '\\', '$', '`', ';', '|', '&', '(', ')', '<', '>', '*', '?', '[',
    ]) {
        return None;
    }
    let entry = aft_db::asked_programs::lookup(name)?;
    let programs = metadata
        .closed_logins
        .as_ref()?
        .places
        .as_ref()?
        .programs
        .as_ref()?;
    programs.asks_by_name(name).then_some(entry.invocation.name)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn note_program_ran_inside(metadata: &mut PersistedTask, program: &str) {
    if let Some(programs) = metadata
        .closed_logins
        .as_mut()
        .and_then(|closed| closed.places.as_mut())
        .and_then(|places| places.programs.as_mut())
    {
        programs.inside(program);
    }
}

/// The first program whose message about a missing login is in the output, if
/// the sandbox can be the reason for it.
pub(super) fn find(
    metadata: &PersistedTask,
    lines: &[String],
    enforced: &Enforced,
) -> Option<MissedLogin> {
    let closed = metadata.closed_logins.as_ref()?;
    let roots: Vec<PathBuf> = metadata
        .project_root
        .iter()
        .chain([&metadata.workdir])
        .cloned()
        .collect();
    find_with(closed, lines, |program| {
        may_have_login(program, &roots, |file| !stayed_open(file, enforced))
    })
}

pub(super) fn find_place(
    metadata: &PersistedTask,
    lines: &[String],
    enforced: &Enforced,
    failed: bool,
) -> Option<MissedLogin> {
    let closed = metadata.closed_logins.as_ref()?;
    let place = closed
        .places
        .as_ref()?
        .find(metadata, lines, enforced, failed)?;
    Some(MissedLogin::Place {
        place,
        escape_advice: closed.escape_advice,
    })
}

fn find_with(
    closed: &ClosedLogins,
    lines: &[String],
    may_have_login: impl Fn(LoginProgram) -> bool,
) -> Option<MissedLogin> {
    let mut before = "";
    lines.iter().find_map(|line| {
        let program = says_no_login(line, std::mem::replace(&mut before, line))?;
        let has_own_line = match program {
            LoginProgram::Gh => closed.gh_broker,
            LoginProgram::Git => closed.git_cards,
            _ => false,
        };
        (!has_own_line && may_have_login(program)).then_some(MissedLogin::Program {
            program,
            escape_advice: closed.escape_advice,
        })
    })
}

/// The program whose message about a missing login is the whole of `line`.
/// `before` is the line above it.
fn says_no_login(line: &str, before: &str) -> Option<LoginProgram> {
    [
        (LoginProgram::Gh, gh as fn(&str, &str) -> bool),
        (LoginProgram::Git, git),
        (LoginProgram::Npm, npm),
        (LoginProgram::Cargo, cargo),
        (LoginProgram::Docker, docker),
    ]
    .into_iter()
    .find_map(|(program, says)| says(line, before).then_some(program))
}

/// From cli/cli: `authHelp` in `cmd/gh/main.go` (2.0 to 2.16) and in
/// `pkg/cmd/root` (2.40 to 2.83 and current), and the commands `auth status`
/// and `auth token` of the same versions. An answer 401 from GitHub isn't
/// here: a login that expired gives that too.
fn gh(line: &str, _: &str) -> bool {
    const MESSAGES: [&str; 8] = [
        "To get started with GitHub CLI, please run:  gh auth login",
        "To get started with GitHub CLI, please run:  gh auth login -s codespace",
        "To authenticate, please run `gh auth login`.",
        // With the variable `CI` or `GITHUB_ACTIONS`.
        "gh: To use GitHub CLI in automation, set the GH_TOKEN environment variable.",
        "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN environment variable. Example:",
        "You are not logged into any GitHub hosts. To log in, run: gh auth login",
        "You are not logged into any GitHub hosts. Run gh auth login to authenticate.",
        "no oauth token",
    ];
    MESSAGES.contains(&line)
        || [
            "You are not logged into any accounts on ",
            "no oauth token found for ",
        ]
        .iter()
        .any(|start| line.strip_prefix(start).is_some_and(is_word))
}

/// From git/git: `git_prompt` in `prompt.c` and `credential_fill` in
/// `credential.c` (2.34 and current), and recorded from 2.54. The reason at the
/// end is the system's text for a terminal that is missing or closed to the
/// command, or Git's own. Over ssh Git asks for no login.
fn git(line: &str, _: &str) -> bool {
    const REASONS: [&str; 7] = [
        "terminal prompts disabled",
        "No such device or address",
        "Device not configured",
        "Inappropriate ioctl for device",
        "No such file or directory",
        "Permission denied",
        "Operation not permitted",
    ];
    line == "fatal: unable to get password from user"
        || ["Username", "Password"].iter().any(|what| {
            line.strip_prefix("fatal: could not read ")
                .and_then(|rest| rest.strip_prefix(what))
                .and_then(|rest| rest.strip_prefix(" for 'https://"))
                .and_then(|rest| rest.split_once("': "))
                .is_some_and(|(address, reason)| is_word(address) && REASONS.contains(&reason))
        })
}

/// From npm/cli: `lib/utils/error-message.js` (6.14, 8.19 and current), and
/// recorded from npm 8.19 and 11.13. npm uses this code only when it has no
/// login for the registry. E401 isn't here: a refused login gives that too.
fn npm(line: &str, _: &str) -> bool {
    matches!(line, "npm error code ENEEDAUTH" | "npm ERR! code ENEEDAUTH")
}

/// From rust-lang/cargo: `AuthorizationError` in `util/auth` (0.70 to 0.92 and
/// current), the older text in `ops/registry.rs` (0.50) and
/// `crates-io/lib.rs`, and recorded from 1.99. "token rejected" isn't here:
/// that is a login that the registry refused. Cargo prints the message as its
/// error, or below "Caused by:" and indented.
fn cargo(line: &str, before: &str) -> bool {
    let indented = || line.strip_prefix("  ").filter(|_| before == "Caused by:");
    let Some(message) = line.strip_prefix("error: ").or_else(indented) else {
        return false;
    };
    if matches!(
        message,
        "no token found, please run `cargo login`"
            | "no token found, please run `cargo login --registry crates-io`"
            | "no upload token found, please run `cargo login`"
            | "no upload token found, please run `cargo login` or pass `--token`"
    ) {
        return true;
    }
    message
        .strip_prefix("no token found for `")
        .and_then(|rest| rest.split_once('`'))
        .is_some_and(|(registry, rest)| {
            !registry.is_empty()
                && (rest.is_empty()
                    || rest
                        .strip_prefix(", please run `cargo login --registry ")
                        .and_then(|rest| rest.strip_suffix('`'))
                        .is_some_and(is_word))
        })
}

/// From distribution/distribution: `ErrNoBasicAuthCredentials` in the
/// registry client that Docker 24 and older builds in, and from containerd's
/// `authorizer.go`, whose text Docker's current daemon passes on. Docker puts
/// the request that failed in front. "pull access denied ... may require
/// 'docker login'" isn't here: a misspelled image name gives that too.
fn docker(line: &str, _: &str) -> bool {
    const CAUSE: &str = "no basic auth credentials";
    line == CAUSE
        || ([
            "Error response from daemon: ",
            "ERROR: ",
            "push access denied, ",
        ]
        .iter()
        .any(|start| line.starts_with(start))
            && line
                .strip_suffix(CAUSE)
                .is_some_and(|rest| rest.ends_with(": ")))
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && !text.contains([' ', '\'', '"', '`'])
}

/// Whether the command could read this login file after all.
fn stayed_open(file: &Path, enforced: &Enforced) -> bool {
    // On Windows either side can carry the `\\?\` prefix.
    let plain = |path: &Path| {
        if cfg!(windows) {
            crate::windows_path::normalize_windows_path(path)
        } else {
            path.to_path_buf()
        }
    };
    let is_open = |file: &Path| {
        let file = plain(file);
        enforced
            .open_reads
            .iter()
            .any(|open| file.starts_with(plain(Path::new(open))))
    };
    // The launcher names a path with its links resolved.
    is_open(file) || std::fs::canonicalize(file).is_ok_and(|resolved| is_open(&resolved))
}

fn may_have_login(
    program: LoginProgram,
    roots: &[PathBuf],
    closed: impl Fn(&Path) -> bool,
) -> bool {
    #[cfg(test)]
    if let Some(home) = TEST_HOME.with(|slot| slot.borrow().clone()) {
        return program.may_have_login(&home, roots, |_| None, closed);
    }
    let home: &Path = &aft_base::read_deny::home_folder();
    program.may_have_login(home, roots, |key| std::env::var_os(key), closed)
}

#[cfg(test)]
thread_local! {
    /// The home folder to look for login files in, instead of the real one.
    pub(super) static TEST_HOME: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[path = "closed_login_tests.rs"]
mod tests;
