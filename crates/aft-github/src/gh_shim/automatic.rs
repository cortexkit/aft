//! The shim while nobody set `github.shim`.
//!
//! It then governs `gh` only where a repository has a bot, whichever agent the
//! bot belongs to. Everywhere else a command runs as if AFT were not there.
//! `github.shim: true` (every repository) and `false` (never) always win.
//!
//! "Has a bot" is what Service Connections said last, see
//! [`live_owners::known`]. Its silence never changes that: while a repository
//! is known to have a bot and the current owner cannot be read, a write is
//! refused and does not become the person's.
//!
//! Two processes take part. The daemon puts the shim on a shell's `PATH` once
//! any bot is known and marks the shell with [`AUTOMATIC_ENV`]. The shim then
//! decides for each command by the repository the command is aimed at.

use std::cell::Cell;
use std::sync::OnceLock;

use super::live_owners::known;
use super::*;
use crate::config::GithubConfig;

mod target;

/// Marks a shell that got the shim without a setting. A shell can set it too,
/// so it counts only without the marker of an explicit `github.shim: true`.
pub const AUTOMATIC_ENV: &str = "AFT_GH_SHIM_AUTOMATIC";
/// The daemon's connection file for such a shell. An explicit setting comes
/// with a configuration file that names it; here there may be none.
pub const CONNECTION_FILE_ENV: &str = "AFT_GH_SHIM_CONNECTION_FILE";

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

/// The variables of a main agent's shell that got the shim automatically.
pub fn shell_environment() -> Vec<(&'static str, String)> {
    let mut environment = vec![(AUTOMATIC_ENV, "1".to_string())];
    if let Some(path) = DAEMON_CONNECTION.get() {
        environment.push((CONNECTION_FILE_ENV, path.to_string_lossy().into_owned()));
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

/// The daemon's connection file, where the configuration names none.
pub(super) fn connection_file() -> Option<PathBuf> {
    if !active() {
        return None;
    }
    let path = crate::environment::non_empty_os_var(CONNECTION_FILE_ENV).map(PathBuf::from)?;
    path.is_absolute().then_some(path)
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
    /// `gh` would write to a repository with a bot, but the shim's own reading
    /// of the checkout names another one.
    Refused(String),
}

/// Decide the route, or `None` when the shell got the shim by a setting.
pub(super) fn route(args: &[OsString], paths: &StatePaths, cwd: &Path) -> Option<Route> {
    if !active() {
        return None;
    }
    let bots = known::Bots::read(&paths.root);
    if !bots.any() {
        return Some(Route::Plain);
    }
    let has_bot = |repository: &str| bots.of(repository) != known::Bot::None;
    let repository = match target::find(args, cwd, &has_bot) {
        target::Target::Named(repository) => repository,
        target::Target::Checkout { gh, origin } if origin.as_ref() == Some(&gh) => gh,
        target::Target::Checkout { gh, origin } => {
            // The governed path would take `origin`, not this repository.
            if is_unbound_safe(args) || !has_bot(&gh) {
                return Some(Route::Plain);
            }
            return Some(Route::Refused(live_owners::other_remote(
                &write_command(args),
                &gh,
            )));
        }
        target::Target::Nothing => return Some(Route::Plain),
    };
    Some(match bots.of(&repository) {
        known::Bot::None => Route::Plain,
        known::Bot::Listed => Route::Governed(Switched::on(&OWNER_UNREAD, false)),
        known::Bot::Unread => Route::Governed(Switched::on(&OWNER_UNREAD, true)),
    })
}

type NativeDispatch<'a> = dyn FnMut(
        Option<&manifest_guard::ManifestGuard<'_>>,
        &[OsString],
        &relay_client::CommandRelay,
    ) -> i32
    + 'a;

/// Take the route of a command that starts, or return how it already ended.
/// The result must live while a governed command runs.
pub(super) fn enter(
    args: &[OsString],
    paths: &StatePaths,
    native: &mut NativeDispatch<'_>,
) -> Result<Option<Switched>, i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match route(args, paths, &cwd) {
        None => Ok(None),
        Some(Route::Governed(owner)) => Ok(Some(owner)),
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
#[path = "automatic_tests.rs"]
mod tests;
