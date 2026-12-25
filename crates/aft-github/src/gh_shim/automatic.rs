//! The shim while nobody set `github.shim`.
//!
//! It then governs `gh` only where a repository has a bot, whichever agent the
//! bot belongs to. Everywhere else a command runs as if AFT were not there.
//! `github.shim: true` (every repository) and `false` (never) always win.
//!
//! "Has a bot" is what Service Connections said last, see
//! [`live_owners::known`]. Its silence never changes that: while a repository
//! is known to have a bot and the current owner cannot be read, a write is
//! refused and does not become the person's. The same holds for a write whose
//! repository the shim can't tell.
//!
//! Two processes take part. The daemon puts the shim on a shell's `PATH` once
//! any bot is known and marks the shell with [`AUTOMATIC_ENV`]. The shim then
//! decides for each command by the repository the command is aimed at.

use std::cell::Cell;
use std::sync::OnceLock;

use super::live_owners::known;
use super::*;
use crate::config::GithubConfig;

mod aliases;
mod credentials;
mod named;
mod renamed;
mod target;

/// Marks a shell that got the shim without a setting. A shell can set it too,
/// so it counts only without the marker of an explicit `github.shim: true`.
pub const AUTOMATIC_ENV: &str = "AFT_GH_SHIM_AUTOMATIC";
/// The daemon's connection file for such a shell. An explicit setting comes
/// with a configuration file that names it; here there may be none.
pub const CONNECTION_FILE_ENV: &str = "AFT_GH_SHIM_CONNECTION_FILE";

/// The state folder of the daemon that marked such a shell.
pub const STATE_DIR_ENV: &str = "AFT_GH_SHIM_AUTOMATIC_STATE_DIR";

/// The bots that the daemon knows but couldn't write to its state folder before
/// it started such a shell.
pub const UNWRITTEN_ENV: &str = "AFT_GH_SHIM_AUTOMATIC_UNWRITTEN";

static DAEMON_CONNECTION: OnceLock<PathBuf> = OnceLock::new();

/// Note the connection file this daemon module was started with.
pub(super) fn note_daemon_connection(path: &Path) {
    let _ = DAEMON_CONNECTION.set(path.to_path_buf());
}

/// Whether shells get the shim although nobody set it: a bot is connected.
pub fn in_the_way(config: &GithubConfig) -> bool {
    !config.shim && config.shim_automatic && live_owners::for_daemon().knows_a_bot()
}

/// Whether a main agent's shell gets the shim, by setting or automatically.
pub fn interposed(config: &GithubConfig) -> bool {
    config.shim || in_the_way(config)
}

/// Whether a worker's shell gets the read broker. Without a setting it needs
/// the current list, because a worker may only read as the bot.
pub fn serves_workers(config: &GithubConfig) -> bool {
    config.shim || (in_the_way(config) && live_owners::for_daemon().has_list())
}

/// Ask Service Connections again who decides, and for its list, if either is
/// unknown. Every start of a
/// command calls this, because only sessions with an agent ask by themselves.
/// Returns at once.
pub fn ask_again(config: &GithubConfig, storage: &Path) {
    if !config.shim && config.shim_automatic {
        crate::gh_shim_speech::service::learn_in_background(storage);
    }
}

/// The variables of a main agent's shell that got the shim automatically.
pub fn shell_environment() -> Vec<(&'static str, String)> {
    let state = StatePaths::process_root();
    let mut environment = vec![
        (AUTOMATIC_ENV, "1".to_string()),
        (STATE_DIR_ENV, state.to_string_lossy().into_owned()),
    ];
    if let Some(path) = DAEMON_CONNECTION.get() {
        environment.push((CONNECTION_FILE_ENV, path.to_string_lossy().into_owned()));
    }
    if let Some(bots) = live_owners::for_daemon().unwritten() {
        environment.push((UNWRITTEN_ENV, bots));
    }
    environment
}

thread_local! {
    static LAUNCHING: Cell<bool> = const { Cell::new(false) };
    static OWNER_UNREAD: Cell<bool> = const { Cell::new(false) };
}

/// Sets one of the switches above until it is dropped.
pub struct Switched(&'static std::thread::LocalKey<Cell<bool>>, bool);

impl Switched {
    fn on(switch: &'static std::thread::LocalKey<Cell<bool>>, value: bool) -> Self {
        Self(switch, switch.replace(value))
    }
}

impl Drop for Switched {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// While this lives, a command that starts on this thread prepares its bot
/// writes for the given configuration.
pub fn launch(config: &GithubConfig) -> Switched {
    Switched::on(&LAUNCHING, !config.shim && config.shim_automatic)
}

pub(crate) fn launching() -> bool {
    LAUNCHING.get()
}

/// Whether this process is the shim in a shell that got it automatically. A
/// jailed worker never counts: it has no `gh` of the person's, setting or not.
pub(super) fn active() -> bool {
    enable_gate::automatic_marker() && !native_guard::native_sandbox_active()
}

/// Whether AFT marked this shell or tool as a worker's.
pub(super) fn worker_marked() -> bool {
    std::env::var_os(crate::gh_shim_paths::GH_SHIM_WORKER_ENV).is_some()
}

/// The state folder of the AFT that marked this shell. The shell's own
/// `HOME` or `XDG_STATE_HOME` can lead to another one.
pub(super) fn state_dir() -> Option<PathBuf> {
    if !enable_gate::automatic_marker() {
        return None;
    }
    crate::environment::non_empty_os_var(STATE_DIR_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The daemon's connection file, where the configuration names none.
pub(super) fn connection_file() -> Option<PathBuf> {
    if !active() {
        return None;
    }
    let path = crate::environment::non_empty_os_var(CONNECTION_FILE_ENV).map(PathBuf::from)?;
    path.is_absolute().then_some(path)
}

/// Whether an alias in the person's `gh` configuration may stand behind these
/// arguments.
pub(super) fn may_be_an_alias(args: &[OsString]) -> bool {
    aliases::of(args) != aliases::Alias::None
}

/// Whether this command's repository is known to have a bot whose owner cannot
/// be read now. The list then counts as unread, whatever the file says.
pub(super) fn owner_unread() -> bool {
    OWNER_UNREAD.get()
}

/// What the shim does with a command in an automatic shell.
pub(super) enum Route {
    /// No bot is involved: run the real `gh`, untouched.
    Plain,
    /// The repository has a bot: go on as with `github.shim: true`.
    Governed(Switched),
    /// The same for a command that names the repository by a former name.
    Renamed(Switched, renamed::Rewritten),
    /// The command may write to a repository with a bot, but the governed path
    /// would read another target or none.
    Refused(String),
}

/// Decide the route, or `None` when the shell got the shim by a setting.
pub(super) fn route(args: &[OsString], paths: &StatePaths, cwd: &Path) -> Option<Route> {
    if !active() {
        return None;
    }
    let worker = worker_marked();
    if !worker && credentials::asked_by_git(args) {
        return Some(Route::Plain);
    }
    let bots = known::Bots::read(&paths.root);
    let decision = if bots.any() {
        decide(args, cwd, &bots, &paths.root, worker, 0)
    } else {
        Decision::Plain
    };
    Some(match decision {
        // A worker writes and reads only as the bot. The governed path refuses
        // it wherever that isn't possible.
        Decision::Plain if worker => Route::Governed(Switched::on(&OWNER_UNREAD, false)),
        Decision::Plain => Route::Plain,
        Decision::Governed { unread } => Route::Governed(Switched::on(&OWNER_UNREAD, unread)),
        Decision::Renamed { command, unread } => {
            Route::Renamed(Switched::on(&OWNER_UNREAD, unread), command)
        }
        Decision::Refused(text) => Route::Refused(text),
    })
}

enum Decision {
    Plain,
    Governed {
        unread: bool,
    },
    /// As above, but with today's name in the command.
    Renamed {
        command: renamed::Rewritten,
        unread: bool,
    },
    Refused(String),
}

impl Decision {
    fn by(bots: &known::Bots, repository: &str) -> Self {
        match bots.of(repository) {
            known::Bot::None => Self::Plain,
            known::Bot::Listed => Self::Governed { unread: false },
            known::Bot::Unread => Self::Governed { unread: true },
            known::Bot::Unusable => {
                let reason = bots.unusable(repository).unwrap_or_default();
                Self::Refused(live_owners::unusable_bot(reason).to_string())
            }
        }
    }

    /// `gh` would write to a repository that the shim can't tell. The refusal
    /// advises `GH_REPO`, so a command that ignores it goes on as with a setting
    /// and gets the refusal that fits it. So does the operator bypass, which is
    /// refused there or leaves an audit line.
    fn unsure(args: &[OsString], like: Option<&str>) -> Self {
        // `gh repo` ignores it, too, but the variable confirms its argument.
        let helps = named::reads_gh_repo(args) || named::own_target(args).is_some();
        if native_guard::operator_bypass_requested() || !helps {
            Self::Governed { unread: false }
        } else {
            Self::Refused(live_owners::target_unread(&write_command(args), like))
        }
    }
}

/// An alias counts as the command it stands for. The governed path runs none, so
/// it refuses one behind which a write to a bot's repository stands.
fn decide(
    args: &[OsString],
    cwd: &Path,
    bots: &known::Bots,
    root: &Path,
    worker: bool,
    depth: usize,
) -> Decision {
    match aliases::of(args) {
        aliases::Alias::None => decide_command(args, cwd, bots, root, worker),
        aliases::Alias::Command(command) if depth < 8 => {
            match decide(&command, cwd, bots, root, worker, depth + 1) {
                Decision::Renamed { unread, .. } => Decision::Governed { unread },
                decision => decision,
            }
        }
        // What the alias runs isn't known, but its text can still be searched
        // for a bot's repository.
        aliases::Alias::Text(text) if !bots.lost() && !named::in_text(&text, bots) => {
            decide_command(args, cwd, bots, root, worker)
        }
        aliases::Alias::Text(_) => Decision::Governed { unread: false },
        // The governed path runs no alias, whatever stands behind it.
        aliases::Alias::Command(_) | aliases::Alias::Unreadable => {
            Decision::Governed { unread: false }
        }
        // A `gh` in the text starts the shim again.
        aliases::Alias::Shell(text) => {
            let words: Vec<_> = text.split_whitespace().map(OsString::from).collect();
            named::bot(&words, bots).map_or(Decision::Plain, |repository| {
                Decision::by(bots, &repository)
            })
        }
    }
}

/// The list has only today's name of each repository, so a write whose
/// repository has no bot there may still name one with a bot.
fn decide_command(
    args: &[OsString],
    cwd: &Path,
    bots: &known::Bots,
    root: &Path,
    worker: bool,
) -> Decision {
    let decision = decide_by_list(args, cwd, bots, worker);
    if worker || bots.lost() || is_unbound_safe(args) {
        return decision;
    }
    match decision {
        Decision::Plain => {
            let targets = renamed::targets(args, cwd, bots);
            renamed::decide(args, &targets, bots, root).unwrap_or(Decision::Plain)
        }
        // The person's `gh` won't get this command. It is only worth a question
        // whether the bot can send it, because it names the bot's repository by
        // a former name.
        decision => {
            if named::bot(args, bots).is_some() || api_rules::command_is_hidden(args) {
                return decision;
            }
            match renamed::decide(args, &renamed::spelled(args), bots, root) {
                Some(renamed @ Decision::Renamed { .. }) => renamed,
                _ => decision,
            }
        }
    }
}

fn decide_by_list(args: &[OsString], cwd: &Path, bots: &known::Bots, worker: bool) -> Decision {
    let has_bot = |repository: &str| bots.has(repository);
    let read = is_unbound_safe(args);
    if read && !worker && !is_local_auth_status(args) {
        // The governed path would hand it to the same `gh`, after it asked the
        // daemon. Without that, no read waits for one that doesn't answer.
        return Decision::Plain;
    }
    if read {
        // A worker reads as the bot, and the shim answers `gh auth status`
        // itself.
        let repository = match TargetRepository::from_invocation(args).named() {
            Some(named) => canonical_repository_key(named),
            None => match target::checkout(cwd, &has_bot) {
                target::Checkout::Of { gh, origin } if origin.as_ref() == Some(&gh) => Some(gh),
                _ => None,
            },
        };
        return match repository.map(|repository| Decision::by(bots, &repository)) {
            // Only a write needs the bot.
            Some(Decision::Refused(_)) => Decision::Governed { unread: false },
            decision => decision.unwrap_or(Decision::Plain),
        };
    }
    if let Some(repository) = named::bot(args, bots) {
        return Decision::by(bots, &repository);
    }
    if api_rules::command_is_hidden(args) {
        // The words don't show what `gh` runs, so they don't show its target.
        return Decision::Governed { unread: false };
    }
    if bots.lost() {
        // Any repository may have a bot, and this command names none.
        return match target::checkout(cwd, &has_bot) {
            target::Checkout::Of { .. } => Decision::Governed { unread: true },
            _ if named::needs_no_repository(args) => Decision::Plain,
            _ => Decision::Refused(live_owners::owner_unread(&write_command(args), None)),
        };
    }
    match named::elsewhere(args, bots) {
        named::Elsewhere::Yes => return Decision::Plain,
        named::Elsewhere::Unreadable(like) => return Decision::unsure(args, like.as_deref()),
        named::Elsewhere::No => {}
    }
    match target::checkout(cwd, &has_bot) {
        target::Checkout::Of { gh, origin } if has_bot(&gh) => {
            if let Some(target) = named::own_target(args) {
                // The shim may take the value of a flag it doesn't know for the
                // target, so only `GH_REPO` with the same repository proves it.
                return Decision::unsure(args, Some(&target));
            }
            let unusable = bots.of(&gh) == known::Bot::Unusable;
            let own = origin.as_ref() == Some(&gh);
            if own && !unusable {
                return Decision::by(bots, &gh);
            }
            if named::needs_no_checkout(args) || !named::takes_the_checkout(args) {
                return Decision::Governed { unread: false };
            }
            if unusable {
                return Decision::by(bots, &gh);
            }
            // The governed path would take `origin`, not this repository.
            return Decision::Refused(live_owners::other_remote(&write_command(args), &gh));
        }
        // This may be a bot's checkout. What the command writes to is clear, so
        // the governed path can say why it refuses.
        target::Checkout::Maybe(_) | target::Checkout::Unreadable
            if named::needs_no_checkout(args) =>
        {
            return Decision::Governed { unread: false };
        }
        target::Checkout::Maybe(like) => return Decision::unsure(args, Some(&like)),
        target::Checkout::Unreadable => return Decision::unsure(args, None),
        target::Checkout::Of { .. } | target::Checkout::None => {}
    }
    if named::hides_its_repository(args) {
        return Decision::unsure(args, None);
    }
    Decision::Plain
}

/// Refuse a write to a repository whose bot AFT may not use, where the shim is
/// on by a setting. No one may write there as the person either, so the operator
/// bypass doesn't help. A worker's write is refused anyway.
fn refuse_unusable(args: &[OsString], paths: &StatePaths) -> Option<i32> {
    let live_owners::OwnerView::Live(Some(list)) = live_owners::view(paths) else {
        return None;
    };
    if !list.has_unusable() || worker_marked() || is_unbound_safe(args) {
        return None;
    }
    let bots = known::Bots::of_unusable(&list);
    let of_checkout = || {
        let takes = named::takes_the_checkout(args) && !named::needs_no_checkout(args);
        let cwd = std::env::current_dir().ok().filter(|_| takes)?;
        TargetRepository::from_invocation(args).repository_key(&cwd)
    };
    let repository = named::bot(args, &bots).or_else(of_checkout)?;
    let text = live_owners::unusable_bot(list.unusable(&repository)?);
    Some(refuse(RefusalCode::UnboundTarget, text))
}

/// Today's name for a write under a former one, where the shim is on by a
/// setting. Without it, the write is refused although the repository has a bot.
fn renamed_by_setting(
    args: &[OsString],
    paths: &StatePaths,
) -> Result<Option<renamed::Rewritten>, i32> {
    let live_owners::OwnerView::Live(Some(list)) = live_owners::view(paths) else {
        return Ok(None);
    };
    let bots = known::Bots::of_list(&list);
    if !bots.any()
        || worker_marked()
        || is_unbound_safe(args)
        || api_rules::command_is_hidden(args)
        || named::bot(args, &bots).is_some()
    {
        return Ok(None);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let targets = renamed::governed_targets(args, &cwd);
    // The daemon may have to say whether this session has a `gh` at all, so it
    // is asked last.
    if targets.is_empty()
        || targets.iter().any(|target| target.has_a_bot(&bots))
        || native_guard::permission_from_process().is_err()
    {
        return Ok(None);
    }
    match renamed::decide(args, &targets, &bots, &paths.root) {
        Some(Decision::Renamed { command, .. }) => Ok(Some(command)),
        Some(Decision::Refused(text)) => Err(refuse(RefusalCode::UnboundTarget, &text)),
        _ => Ok(None),
    }
}

type NativeDispatch<'a> = dyn FnMut(
        Option<&manifest_guard::ManifestGuard<'_>>,
        &[OsString],
        &relay_client::CommandRelay,
    ) -> i32
    + 'a;

/// How a command goes on. It must live while a governed command runs.
#[derive(Default)]
pub(super) struct Entered {
    _owner: Option<Switched>,
    renamed: Option<renamed::Rewritten>,
}

impl Entered {
    /// The arguments to go on with, instead of the given ones.
    pub(super) fn args<'a>(&'a self, given: &'a [OsString]) -> &'a [OsString] {
        self.renamed.as_ref().map_or(given, |command| &command.args)
    }
}

/// Take the route of a command that starts, or return how it already ended.
pub(super) fn enter(
    args: &[OsString],
    paths: &StatePaths,
    native: &mut NativeDispatch<'_>,
) -> Result<Entered, i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match route(args, paths, &cwd) {
        None if enable_gate::operator_disabled() => Ok(Entered::default()),
        None => match refuse_unusable(args, paths) {
            Some(status) => Err(status),
            None => Ok(Entered {
                _owner: None,
                renamed: renamed_by_setting(args, paths)?,
            }),
        },
        Some(Route::Governed(owner)) => Ok(Entered {
            _owner: Some(owner),
            renamed: None,
        }),
        Some(Route::Renamed(owner, command)) => Ok(Entered {
            _owner: Some(owner),
            renamed: Some(command),
        }),
        Some(Route::Refused(text)) => Err(refuse(RefusalCode::UnboundTarget, &text)),
        Some(Route::Plain) => Err(native(
            None,
            args,
            &relay_client::CommandRelay::from_process(),
        )),
    }
}

/// End as a shell does that finds no `gh`.
pub(super) fn gh_not_found() -> i32 {
    eprintln!("gh: command not found");
    127
}

#[cfg(test)]
#[path = "automatic_record_tests.rs"]
mod record_tests;
#[cfg(test)]
#[path = "automatic_renamed_tests.rs"]
mod renamed_tests;
#[cfg(test)]
#[path = "automatic_target_tests.rs"]
mod target_tests;
#[cfg(test)]
#[path = "automatic_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "automatic_unusable_tests.rs"]
mod unusable_tests;
