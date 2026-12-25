//! Says why a silent command may hang on macOS.
//!
//! macOS asks the person before a program may read an external disk, Downloads,
//! Documents, Desktop or iCloud Drive. Until the person answers, the access
//! hangs, and the command prints nothing that would explain it. So when a
//! running command has been silent for a while and works in such a folder, AFT
//! opens the folder itself. If that hangs as well, the next reply about the
//! command says so.
//!
//! An open that hangs also takes a place in macOS's own queue, so there is at
//! most one at a time for a folder, and at most one in five minutes. It runs on
//! its own thread: neither a command nor a reply ever waits for it.

use super::{BgTask, BgTaskRegistry};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// How long a command prints nothing before AFT looks at its folders.
const SILENCE: Duration = Duration::from_secs(20);
/// A folder that takes longer to open doesn't answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
/// The least time between two opens of the same folder.
const AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);

/// Opens a folder, and returns when macOS has let it or refused it.
type Open = Arc<dyn Fn(&Path) + Send + Sync>;

struct Check {
    started: Instant,
    answered: Arc<AtomicBool>,
}

/// The opens of guarded folders. One value serves the whole process, because
/// the limits count for a folder, whatever project asks about it.
pub struct FolderChecks {
    home: Option<PathBuf>,
    silence: Duration,
    answer_within: Duration,
    open: Open,
    checks: Mutex<HashMap<PathBuf, Check>>,
}

impl FolderChecks {
    fn new(home: Option<PathBuf>, silence: Duration, answer_within: Duration, open: Open) -> Self {
        Self {
            home,
            silence,
            answer_within,
            open,
            checks: Mutex::default(),
        }
    }

    /// Checks that don't wait for real time and open folders with `open`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(home: &Path, open: impl Fn(&Path) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self::new(
            Some(home.to_owned()),
            Duration::ZERO,
            Duration::ZERO,
            Arc::new(open),
        ))
    }

    fn system() -> Option<Arc<Self>> {
        static SYSTEM: OnceLock<Arc<FolderChecks>> = OnceLock::new();
        // Unit tests on a Mac mustn't open the person's folders.
        (cfg!(target_os = "macos") && !cfg!(test)).then(|| {
            Arc::clone(SYSTEM.get_or_init(|| {
                Arc::new(Self::new(
                    std::env::var_os("HOME").map(PathBuf::from),
                    SILENCE,
                    ANSWER_WITHIN,
                    // macOS guards the list of files, not only the folder.
                    Arc::new(|folder| {
                        if let Ok(mut files) = std::fs::read_dir(folder) {
                            let _ = files.next();
                        }
                    }),
                ))
            }))
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, Check>> {
        self.checks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether an open of `folder` runs for the caller: a new one, or one that
    /// another command started and that hasn't ended. `false` if the last one
    /// is too recent for another.
    fn ask(&self, folder: &Path, now: Instant) -> bool {
        let mut checks = self.lock();
        if let Some(check) = checks.get(folder) {
            if !check.answered.load(Ordering::Acquire) {
                return true;
            }
            if now.saturating_duration_since(check.started) < AGAIN_AFTER {
                return false;
            }
        }
        checks.retain(|_, check| {
            !check.answered.load(Ordering::Acquire)
                || now.saturating_duration_since(check.started) < AGAIN_AFTER
        });
        let answered = Arc::new(AtomicBool::new(false));
        checks.insert(
            folder.to_owned(),
            Check {
                started: now,
                answered: Arc::clone(&answered),
            },
        );
        drop(checks);
        let (open, path, done) = (
            Arc::clone(&self.open),
            folder.to_owned(),
            Arc::clone(&answered),
        );
        let started = std::thread::Builder::new()
            .name("aft-folder-check".into())
            .spawn(move || {
                open(&path);
                done.store(true, Ordering::Release);
            });
        if let Err(error) = started {
            crate::slog_warn!("couldn't start the check of a folder: {error}");
            answered.store(true, Ordering::Release);
        }
        true
    }

    /// Whether `folder` still doesn't answer, after the time it gets for that.
    fn unanswered(&self, folder: &Path, now: Instant) -> bool {
        self.lock().get(folder).is_some_and(|check| {
            !check.answered.load(Ordering::Acquire)
                && now.saturating_duration_since(check.started) >= self.answer_within
        })
    }

    /// The guarded folders that `command` names or runs in. This only reads the
    /// text: following a link on the disk could hang like the command.
    fn guarded_folders(&self, command: &str, workdir: &Path) -> Vec<PathBuf> {
        let mut folders = Vec::new();
        let mut add = |path: &Path| {
            if let Some(folder) = guarded_folder(path, self.home.as_deref()) {
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
            }
        };
        add(workdir);
        for word in words(command) {
            let value = word.split_once('=').map(|(_, value)| value);
            for path in [Some(word.as_str()), value].into_iter().flatten() {
                add(&workdir.join(self.expand_home(path)));
            }
        }
        folders
    }

    fn expand_home(&self, word: &str) -> PathBuf {
        let rest = ["~", "$HOME", "${HOME}"]
            .into_iter()
            .find_map(|name| word.strip_prefix(name))
            .filter(|rest| rest.is_empty() || rest.starts_with('/'));
        match (rest, &self.home) {
            (Some(rest), Some(home)) => home.join(rest.trim_start_matches('/')),
            _ => PathBuf::from(word),
        }
    }
}

/// The folder around `path` that macOS guards as a whole, if there is one. File
/// names on a Mac's disk ignore case, so these do too.
fn guarded_folder(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    let names = |path: &Path| -> Vec<String> {
        path.iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    };
    let same = |name: Option<&String>, known: &str| {
        name.is_some_and(|name| name.eq_ignore_ascii_case(known))
    };
    if let Some(home) = home.filter(|home| home.parent().is_some()) {
        if let Ok(inside) = plain.strip_prefix(home) {
            let inside = names(inside);
            if let Some(folder) = ["Downloads", "Documents", "Desktop"]
                .into_iter()
                .find(|folder| same(inside.first(), folder))
            {
                return Some(home.join(folder));
            }
            let icloud = ["Library", "Mobile Documents", "com~apple~CloudDocs"];
            if icloud
                .iter()
                .enumerate()
                .all(|(index, name)| same(inside.get(index), name))
            {
                return Some(home.join(icloud.iter().collect::<PathBuf>()));
            }
        }
    }
    let whole = names(&plain);
    if same(whole.get(1), "Volumes") {
        return whole.get(2).map(|disk| Path::new("/Volumes").join(disk));
    }
    None
}

/// The words of a shell command without their quotes. Operators end a word.
/// That is enough to find paths; it doesn't tell a command from its arguments.
fn words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(char) = chars.next() {
        match (quote, char) {
            (Some(open), char) if char == open => quote = None,
            (None, '\'' | '"') => quote = Some(char),
            (None | Some('"'), '\\') => word.extend(chars.next()),
            (None, char)
                if char.is_whitespace()
                    || matches!(char, ';' | '|' | '&' | '<' | '>' | '(' | ')') =>
            {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (_, char) => word.push(char),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// What AFT knows about the folders of one running command.
struct Waiting {
    /// Folders that AFT hasn't opened for this command yet.
    open: Vec<PathBuf>,
    opened: Vec<PathBuf>,
    said: bool,
}

/// The running commands of one registry, by task id.
#[derive(Default)]
pub(super) struct FolderWaits {
    commands: Mutex<HashMap<String, Waiting>>,
    #[cfg(any(test, feature = "test-support"))]
    checks: Mutex<Option<Arc<FolderChecks>>>,
}

impl FolderWaits {
    fn checks(&self) -> Option<Arc<FolderChecks>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(checks) = self
            .checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Some(checks);
        }
        FolderChecks::system()
    }

    fn commands(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
        self.commands.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether the command has printed nothing for `silence`. A capture file is
/// written only when the command prints.
fn silent_for(task: &BgTask, silence: Duration) -> bool {
    if task.started.elapsed() < silence {
        return false;
    }
    [&task.paths.stdout, &task.paths.stderr, &task.paths.pty]
        .into_iter()
        .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
        .max()
        .is_none_or(|printed| {
            SystemTime::now()
                .duration_since(printed)
                .unwrap_or_default()
                >= silence
        })
}

impl BgTaskRegistry {
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_folder_checks_for_test(&self, checks: Arc<FolderChecks>) {
        *self
            .inner
            .folder_waits
            .checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(checks);
    }

    /// Open one guarded folder of a silent command that AFT hasn't opened for it
    /// yet. The watchdog calls this on each of its passes.
    pub(in crate::bash_background) fn check_guarded_folders(&self, task: &BgTask) {
        let Some(checks) = self.inner.folder_waits.checks() else {
            return;
        };
        if task.started.elapsed() < checks.silence {
            return;
        }
        let known = self
            .inner
            .folder_waits
            .commands()
            .get(&task.task_id)
            .map(|waiting| waiting.open.is_empty());
        match known {
            Some(true) => return,
            Some(false) => {}
            None => {
                let Ok(state) = task.lock_state() else {
                    return;
                };
                // A build server's files have nothing to do with this computer.
                if state.metadata.remote.is_some() {
                    return;
                }
                let open = checks.guarded_folders(&state.metadata.command, &state.metadata.workdir);
                drop(state);
                self.inner.folder_waits.commands().insert(
                    task.task_id.clone(),
                    Waiting {
                        open,
                        opened: Vec::new(),
                        said: false,
                    },
                );
            }
        }
        if !silent_for(task, checks.silence) {
            return;
        }
        let now = Instant::now();
        let mut commands = self.inner.folder_waits.commands();
        let Some(waiting) = commands.get_mut(&task.task_id) else {
            return;
        };
        if let Some(index) = waiting
            .open
            .iter()
            .position(|folder| checks.ask(folder, now))
        {
            let folder = waiting.open.remove(index);
            waiting.opened.push(folder);
        }
    }

    /// Forget commands that no longer run.
    pub(in crate::bash_background) fn retain_folder_waits(&self, running: &[Arc<BgTask>]) {
        let mut commands = self.inner.folder_waits.commands();
        if !commands.is_empty() {
            commands.retain(|id, _| running.iter().any(|task| &task.task_id == id));
        }
    }

    /// The line for the next reply about a command that still waits for macOS.
    /// Each command gets it once, so take it only for a reply that shows it.
    pub fn take_folder_wait_line(&self, task_id: &str, session_id: &str) -> Option<String> {
        let checks = self.inner.folder_waits.checks()?;
        let unanswered = |waiting: &Waiting| {
            let now = Instant::now();
            waiting
                .opened
                .iter()
                .find(|folder| !waiting.said && checks.unanswered(folder, now))
                .cloned()
        };
        unanswered(self.inner.folder_waits.commands().get(task_id)?)?;
        let task = self.task_for_session(task_id, session_id)?;
        if !task.is_running() || !silent_for(&task, checks.silence) {
            return None;
        }
        let mut commands = self.inner.folder_waits.commands();
        let waiting = commands.get_mut(task_id)?;
        let folder = unanswered(waiting)?;
        waiting.said = true;
        Some(line(&folder))
    }
}

fn line(folder: &Path) -> String {
    format!(
        "The command is still waiting for macOS to allow access to {}. A permission window may be open on the computer. Ask the person to look.",
        folder.display()
    )
}

#[cfg(all(test, unix))]
#[path = "folder_wait_tests.rs"]
mod tests;
