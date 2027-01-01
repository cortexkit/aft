//! The daemon's two files. Several AFT processes can share a state folder, and
//! each of them holds the list it read last. A lock file keeps them from
//! writing between each other's look at the files and its own write. While
//! another process holds the lock, this one writes nothing: it could put an
//! older list over a newer one, and a write to a repository whose bot is in no
//! file goes out in the person's name.

use super::super::{open_plain, read_plain};
use super::*;

/// What this process knows about the content of the files.
#[derive(Default)]
pub(super) struct Disk {
    /// What it last read or wrote. Anything else comes from another process,
    /// or from a shell.
    pub(super) owners: Content,
    pub(super) known: Content,
    /// Another process's newer list that was left in place, and what this
    /// process had to write then.
    left: Option<(Vec<u8>, Option<Vec<u8>>)>,
    /// The list in force is an answer that just arrived.
    pub(super) fresh: bool,
    /// A thread writes the files once another process gives the lock back.
    waits_for_lock: bool,
}

/// What one of the files holds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Content {
    /// The file surely isn't there.
    #[default]
    Absent,
    /// It is there but can't be read or is no plain file, so any bot may be in it.
    Unreadable,
    Bytes(Vec<u8>),
}

impl Content {
    pub(super) fn of(path: &Path) -> Self {
        let read = when_free(|| {
            let mut bytes = Vec::new();
            open_plain(path, fs::OpenOptions::new().read(true))?
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
        match read {
            // AFT never writes so much, so this is damage from elsewhere.
            Ok(bytes) if bytes.len() as u64 > MAX_FILE_BYTES => Self::Bytes(Vec::new()),
            Ok(bytes) => Self::Bytes(bytes),
            Err(error)
                if missing(&error) && path.symlink_metadata().is_err_and(|e| missing(&e)) =>
            {
                Self::Absent
            }
            Err(_) => Self::Unreadable,
        }
    }

    pub(super) fn view(&self) -> OwnerView {
        match self {
            Self::Absent => OwnerView::Undecided,
            Self::Unreadable => OwnerView::Live(None),
            Self::Bytes(bytes) => OwnerView::decode(bytes),
        }
    }

    pub(super) fn list(&self) -> Option<Arc<OwnerList>> {
        match self.view() {
            OwnerView::Live(list) => list,
            OwnerView::Undecided => None,
        }
    }

    fn written(bytes: Option<&Vec<u8>>) -> Self {
        bytes.map_or(Self::Absent, |bytes| Self::Bytes(bytes.clone()))
    }
}

const LOCK_FILE_NAME: &str = "gh-live-owners.lock";
/// Another process holds the lock for a few milliseconds, or longer on a busy
/// disk. A command that starts waits this long at most.
const LONGEST_LOCK_WAIT: Duration = Duration::from_millis(500);
/// How often the thread that waits for the lock looks at it.
const NEXT_LOCK_LOOK: Duration = Duration::from_millis(20);
/// How long to wait for a file that Windows refuses for the moment.
#[cfg(windows)]
const LONGEST_FILE_WAIT: Duration = Duration::from_millis(500);

impl Disk {
    /// Both files as they were at one moment. The lists move from one file to
    /// the other, so a look at each at another time can miss a bot that was
    /// always in one of them. Reading needs no lock: a shell must not wait for
    /// a process that hangs.
    pub(super) fn load(root: &Path) -> Self {
        Self::settled(|| {
            let owners = Content::of(&root.join(FILE_NAME));
            (owners, Content::of(&root.join(known::KNOWN_FILE_NAME)))
        })
    }

    pub(super) fn settled(mut look: impl FnMut() -> (Content, Content)) -> Self {
        let mut last = look();
        for _ in 0..100 {
            let now = look();
            if now == last {
                let (owners, known) = now;
                return Self {
                    owners,
                    known,
                    ..Self::default()
                };
            }
            last = now;
        }
        // Every look found something else, so any bot may be in the files.
        Self {
            owners: Content::Unreadable,
            known: Content::Unreadable,
            ..Self::default()
        }
    }
}

enum Lock {
    /// It is given back when this is dropped.
    Held { _file: fs::File },
    /// Another process has it.
    Taken,
    /// This folder has no locks, so no process can wait for another.
    Impossible,
}

/// Lock a state folder, waiting this long at most.
fn lock(root: &Path, wait: Duration) -> Lock {
    let impossible = |error: io::Error| {
        crate::slog_warn!("gh_shim: the list of bots is written without its lock: {error}");
        Lock::Impossible
    };
    let mut options = crate::private_storage::options();
    options.write(true).create(true);
    let file = crate::private_storage::create_dir_all(root)
        .and_then(|()| when_free(|| open_plain(&root.join(LOCK_FILE_NAME), &mut options)));
    let file = match file {
        Ok(file) => file,
        Err(error) => return impossible(error),
    };
    let deadline = Instant::now() + wait;
    loop {
        let refused = match file.try_lock() {
            Ok(()) => return Lock::Held { _file: file },
            Err(refused) => refused,
        };
        if Instant::now() >= deadline {
            return match refused {
                fs::TryLockError::WouldBlock => Lock::Taken,
                fs::TryLockError::Error(error) => impossible(error),
            };
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Do one file operation. On Windows, a virus scanner or a shell that reads the
/// file makes it fail for some milliseconds. Giving up at once would let this
/// process miss what another one wrote.
fn when_free<T>(mut run: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING, ERROR_LOCK_VIOLATION,
            ERROR_SHARING_VIOLATION,
        };
        let deadline = Instant::now() + LONGEST_FILE_WAIT;
        loop {
            let result = run();
            let held = matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(io::Error::raw_os_error)
                    .map(|code| code as u32),
                Some(
                    ERROR_ACCESS_DENIED
                        | ERROR_DELETE_PENDING
                        | ERROR_LOCK_VIOLATION
                        | ERROR_SHARING_VIOLATION
                )
            );
            if !held || Instant::now() >= deadline {
                return result;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[cfg(not(windows))]
    run()
}

impl LiveOwners {
    /// Repair a file that was deleted or changed since the daemon wrote it.
    /// Shells follow any file they find, also while nobody decides.
    pub(crate) fn restore_file(&self) {
        self.publish(&mut self.state());
    }

    /// Make the files say what the memory says, except where another process
    /// knows more. The state lock is held, so files are written in the order
    /// the memory changed.
    pub(super) fn publish(&self, state: &mut State) {
        // The waiting thread writes what the memory says when it gets the lock.
        if !state.disk.waits_for_lock {
            let nothing = !state.view.is_live()
                && state.known == known::Known::Never
                && Content::of(&self.path) == Content::Absent
                && Content::of(&self.path.with_file_name(known::KNOWN_FILE_NAME))
                    == Content::Absent;
            if !nothing {
                match lock(&self.root(), LONGEST_LOCK_WAIT) {
                    Lock::Taken => self.publish_later(state),
                    _lock => self.publish_locked(state),
                }
            }
        }
        // An answer that waits for the lock isn't new any more afterwards.
        state.disk.fresh = false;
    }

    fn root(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// Write the files as soon as the other process gives the lock back. The
    /// system takes it from a process that ends.
    fn publish_later(&self, state: &mut State) {
        let this = self.this.clone();
        let started = std::thread::Builder::new()
            .name("gh-bots-write".into())
            .spawn(move || {
                while let Some(owners) = this.upgrade() {
                    let lock = lock(&owners.root(), Duration::ZERO);
                    if !matches!(lock, Lock::Taken) {
                        // Whoever holds the state lock now sees that this
                        // thread writes, so it doesn't wait for the file lock.
                        let mut state = owners.state();
                        state.disk.waits_for_lock = false;
                        owners.publish_locked(&mut state);
                        return;
                    }
                    drop(owners);
                    std::thread::sleep(NEXT_LOCK_LOOK);
                }
            });
        // Without a thread, the next command's start tries again.
        state.disk.waits_for_lock = started.is_ok();
    }

    #[cfg(test)]
    pub(in crate::gh_shim) fn is_written_for_test(&self) -> bool {
        !self.state().disk.waits_for_lock
    }

    /// A file that can't be written is tried again at the next start of a command.
    fn publish_locked(&self, state: &mut State) {
        let known_path = self.path.with_file_name(known::KNOWN_FILE_NAME);
        let known_there = Content::of(&known_path);
        if known_there == Content::Unreadable {
            state.lose();
        } else if known_there != state.disk.known {
            // An answer that just came replaces a list with the same number, but
            // not a newer one: Service Connections can be behind after a start.
            let replaced = |list: &OwnerList| {
                state.disk.fresh
                    && matches!(&state.known, known::Known::List(own)
                        if own.generation == list.generation)
            };
            let news = |list: &Arc<OwnerList>| newer(list, &state.known) && !replaced(list);
            if let Some(theirs) = known_there.list().filter(news) {
                state.adopt(&theirs, Instant::now());
            }
        }
        let owners = state.view.encode();
        if self.leaves_theirs(state, owners.as_ref()) {
            return;
        }
        let known = known::encode(&state.view, &state.known);
        // What is known must be on disk before the list that said it goes, and
        // until the list that says it now is there.
        if known.is_some() {
            if !Self::store(&known_path, known.as_deref()) {
                return;
            }
            state.disk.known = Content::written(known.as_ref());
        }
        if !Self::store(&self.path, owners.as_deref()) {
            return;
        }
        state.disk.owners = Content::written(owners.as_ref());
        state.disk.left = None;
        // Without a list of its own, this process can't say that the file of
        // another one is out of date.
        let own = known_there == state.disk.known;
        if known.is_none() && (own || matches!(state.view, OwnerView::Live(Some(_)))) {
            Self::store(&known_path, None);
            state.disk.known = Content::Absent;
        }
    }

    /// Whether the first file is another process's and must stay.
    fn leaves_theirs(&self, state: &mut State, wanted: Option<&Vec<u8>>) -> bool {
        let found = Content::of(&self.path);
        let unanswered = !state.view.is_live() && state.describe_applied == 0;
        let there = match &found {
            Content::Absent => return false,
            Content::Unreadable => {
                // It may hold a bot that no one else knows.
                state.lose();
                return unanswered;
            }
            Content::Bytes(there) => there,
        };
        if state.disk.owners == found || wanted == Some(there) {
            return false;
        }
        let theirs = found.list();
        if !state.view.is_live() {
            // Only Service Connections can say that its list no longer counts.
            // The bots in it stay known then.
            if let Some(theirs) = &theirs {
                state.adopt(theirs, Instant::now());
            }
            return unanswered;
        }
        let ours = match &state.view {
            OwnerView::Live(Some(list)) => Some(Arc::clone(list)),
            _ => None,
        };
        if let (Some(ours), Some(theirs)) = (&ours, &theirs) {
            if theirs.generation == ours.generation && theirs != ours {
                // The number doesn't move with everything, so it doesn't tell
                // which list is newer. An answer that just came is.
                if !state.disk.fresh {
                    state.adopt(theirs, Instant::now());
                }
                return false;
            }
        }
        let Some(theirs) = theirs.filter(|theirs| {
            ours.as_ref()
                .is_none_or(|ours| theirs.generation > ours.generation)
        }) else {
            return false;
        };
        // Since it was left, Service Connections answered with something else,
        // or confirmed the older list.
        let confirmed = ours.is_some_and(|ours| state.known == known::Known::List(ours));
        let answered =
            state.disk.left.as_ref().is_some_and(|(left, then)| {
                *left == *there && (confirmed || then.as_ref() != wanted)
            });
        if answered {
            return false;
        }
        state.adopt(&theirs, Instant::now());
        state.disk.left = Some((there.clone(), wanted.cloned()));
        true
    }

    fn store(path: &Path, bytes: Option<&[u8]>) -> bool {
        let result = match bytes {
            None => match when_free(|| fs::remove_file(path)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
            Some(bytes) if bytes.len() as u64 > MAX_FILE_BYTES => {
                Err(io::Error::other("the list exceeds the file's size limit"))
            }
            Some(bytes) => Self::replace_file(path, bytes),
        };
        if let Err(error) = &result {
            crate::slog_warn!("gh_shim: could not update {}: {error}", path.display());
        }
        result.is_ok()
    }

    pub(in crate::gh_shim) fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if read_plain(path).is_ok_and(|current| current == bytes) {
            return Ok(());
        }
        if let Some(root) = path.parent() {
            crate::private_storage::create_dir_all(root)?;
        }
        // Other shells may read the file now, so it appears in one rename.
        let temporary = path.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let result =
            write_new(&temporary, bytes).and_then(|()| when_free(|| fs::rename(&temporary, path)));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

/// Whether a list may hold a bot that isn't known here.
fn newer(list: &OwnerList, known: &known::Known) -> bool {
    match known {
        known::Known::Never => true,
        known::Known::List(own) => {
            list.generation > own.generation
                || (list.generation == own.generation && list != own.as_ref())
        }
        known::Known::Lost => false,
    }
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_new(path, bytes)?.sync_all()
}

/// [`write_new`] for a file that needn't outlast a power cut: without the flush
/// to the disk, which takes 4 to 12 ms on a Mac.
pub(super) fn create_new(path: &Path, bytes: &[u8]) -> io::Result<fs::File> {
    let mut options = crate::private_storage::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    Ok(file)
}
