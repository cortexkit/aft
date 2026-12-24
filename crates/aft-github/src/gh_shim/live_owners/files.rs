//! The daemon's two files. Several AFT processes can share a state folder, and
//! each of them holds the list it read last. A lock file keeps them from
//! writing between each other's look at the files and its own write.

use super::*;

/// What this process knows about the content of the files.
#[derive(Default)]
pub(super) struct Disk {
    /// The bytes it last read or wrote. Others come from another process, or
    /// from a shell.
    owners: Option<Vec<u8>>,
    known: Option<Vec<u8>>,
    /// Another process's newer list that was left in place, and what this
    /// process had to write then.
    left: Option<(Vec<u8>, Option<Vec<u8>>)>,
    /// The list in force is an answer that just arrived.
    pub(super) fresh: bool,
}

const LOCK_FILE_NAME: &str = "gh-live-owners.lock";
/// Another process holds the lock for a few milliseconds. If one hangs there,
/// writing without the lock is better than not writing.
const LONGEST_LOCK_WAIT: Duration = Duration::from_secs(2);
/// How long to wait for a file that Windows refuses for the moment.
#[cfg(windows)]
const LONGEST_FILE_WAIT: Duration = Duration::from_millis(500);

impl Disk {
    pub(super) fn load(root: &Path) -> Self {
        Self {
            owners: content(&root.join(FILE_NAME)),
            known: content(&root.join(known::KNOWN_FILE_NAME)),
            left: None,
            fresh: false,
        }
    }
}

/// Hold the lock of a state folder until the result is dropped.
fn lock(root: &Path) -> Option<fs::File> {
    let mut options = crate::private_storage::options();
    options.write(true).create(true);
    let file = options.open(root.join(LOCK_FILE_NAME)).ok()?;
    let deadline = Instant::now() + LONGEST_LOCK_WAIT;
    while file.try_lock().is_err() {
        if Instant::now() >= deadline {
            crate::slog_warn!("gh_shim: the list of bots is written without its lock");
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Some(file)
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

/// The bytes of a file, or `None` without one. One that can't be read has none
/// that anyone could have written.
fn content(path: &Path) -> Option<Vec<u8>> {
    match when_free(|| fs::read(path)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(Vec::new()),
    }
}

fn list_in(bytes: &[u8]) -> Option<Arc<OwnerList>> {
    match OwnerView::decode(bytes) {
        OwnerView::Live(list) => list,
        OwnerView::SignedList => None,
    }
}

impl LiveOwners {
    /// Repair a file that was deleted or changed since the daemon wrote it.
    /// Shells follow any file they find, also while the signed list decides.
    pub(crate) fn restore_file(&self) {
        self.publish(&mut self.state());
    }

    /// Make the files say what the memory says, except where another process
    /// knows more. The state lock is held, so files are written in the order
    /// the memory changed.
    pub(super) fn publish(&self, state: &mut State) {
        let nothing = !state.view.is_live()
            && state.known == known::Known::Never
            && content(&self.path).is_none()
            && content(&self.path.with_file_name(known::KNOWN_FILE_NAME)).is_none();
        if !nothing {
            let _lock = self.path.parent().and_then(lock);
            self.publish_locked(state);
        }
        state.disk.fresh = false;
    }

    fn publish_locked(&self, state: &mut State) {
        let known_path = self.path.with_file_name(known::KNOWN_FILE_NAME);
        let known_there = content(&known_path);
        if known_there != state.disk.known {
            let theirs = known_there.as_deref().and_then(list_in);
            let news = |list: &Arc<OwnerList>| !state.disk.fresh && newer(list, &state.known);
            if let Some(theirs) = theirs.filter(news) {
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
            state.disk.known = known.clone();
        }
        if !Self::store(&self.path, owners.as_deref()) {
            return;
        }
        state.disk.owners = owners;
        state.disk.left = None;
        // Without a list of its own, this process can't say that the file of
        // another one is out of date.
        let own = known_there == state.disk.known;
        if known.is_none() && (own || matches!(state.view, OwnerView::Live(Some(_)))) {
            Self::store(&known_path, None);
            state.disk.known = None;
        }
    }

    /// Whether the first file is another process's and must stay.
    fn leaves_theirs(&self, state: &mut State, wanted: Option<&Vec<u8>>) -> bool {
        let Some(there) = content(&self.path) else {
            return false;
        };
        if state.disk.owners.as_ref() == Some(&there) || wanted == Some(&there) {
            return false;
        }
        let theirs = list_in(&there);
        if !state.view.is_live() {
            // Only Service Connections can say that its list no longer counts.
            // The bots in it stay known then.
            if let Some(theirs) = &theirs {
                state.adopt(theirs, Instant::now());
            }
            return state.describe_applied == 0;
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
                *left == there && (confirmed || then.as_ref() != wanted)
            });
        if answered {
            return false;
        }
        state.adopt(&theirs, Instant::now());
        state.disk.left = Some((there, wanted.cloned()));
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
        if fs::read(path).is_ok_and(|current| current == bytes) {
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
    let mut options = crate::private_storage::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}
