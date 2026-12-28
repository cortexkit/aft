//! Who changed a CortexKit settings file.
//!
//! The CortexKit service sees that a settings file changed, but not who changed
//! it. While a tool call of a known caller runs, AFT writes down every change
//! that the call makes to a settings file, and tells the service afterwards
//! (see [`Reporter`]). The person who is asked to approve the changed settings
//! then sees who made the change.
//!
//! The one rule is never to name a caller for somebody else's change. A change
//! by a file tool is therefore taken from the bytes that the tool wrote, not
//! from a later look at the file, and a change that AFT isn't sure about is
//! left out.
//!
//! Nothing here decides whether a write is allowed; that is
//! [`crate::settings_approval`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sha2::{Digest, Sha256};

mod command;
pub use command::{
    expect_command, may_be_named, may_name_personal, may_name_project, take_command,
    with_config_home, CommandWatch,
};

/// What changed a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// A file tool, which wrote exactly this.
    Tool,
    /// A command: the file changed while it ran, and nobody knows more.
    Command,
}

/// One change of one settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The settings file, spelled as the service spells it.
    pub path: PathBuf,
    /// `sha256:…` of the content before and after, or `None` for no file.
    pub before: Option<String>,
    pub after: Option<String>,
    pub by: By,
    /// What the caller said a command is for.
    pub description: Option<String>,
}

/// Takes the notes about one caller's changes. It must not block: a tool's
/// answer or the end of a command may wait for it.
pub trait Reporter: Send + Sync {
    fn report(&self, note: Note);

    /// Whether the service can attribute this call and has announced that
    /// Settings protection is on. This must not wait for a daemon reply.
    fn protection_on(&self) -> bool {
        false
    }
}

pub const PROTECTION_NOTICE: &str = "Settings protection is on. If this change needs approval, it takes effect only after the person approves it. The card usually appears within about half a minute.";

/// The caller of a note, as the service names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    /// `None` for a session without an agent.
    pub agent_id: Option<String>,
    /// A worker of `agent_id` made the change.
    pub worker: bool,
}

/// Finds out who the author is. `None` when that can't be told for certain.
pub type FindAuthor = Box<dyn FnOnce() -> Option<Author> + Send>;

/// The way to the service, for as long as a connection lasts that takes notes.
pub trait Outlet: Send + Sync {
    /// Send `note` in the background, or drop it.
    fn send(&self, note: Note, author: FindAuthor);
}

/// A larger file is no settings file that a person edits.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

type Checksum = [u8; 32];

fn checksum(bytes: &[u8]) -> Checksum {
    Sha256::digest(bytes).into()
}

fn shown(checksum: Checksum) -> String {
    use std::fmt::Write;
    let mut text = String::from("sha256:");
    for byte in checksum {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

struct Change {
    path: PathBuf,
    before: Option<Checksum>,
    after: Option<Checksum>,
}

impl Change {
    fn note(self, by: By, description: Option<String>) -> Note {
        Note {
            path: self.path,
            before: self.before.map(shown),
            after: self.after.map(shown),
            by,
            description,
        }
    }
}

/// What one tool call did to settings files. The notes go out when the last
/// thread that works for the call is done.
struct Call {
    folder: PathBuf,
    reporter: Arc<dyn Reporter>,
    changes: Mutex<Vec<Change>>,
    /// Set for the command that this call is about to start.
    command: Mutex<Option<CommandWatch>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Call {
    fn record(&self, change: Change) {
        let mut changes = lock(&self.changes);
        // A tool can write a file several times: the edit, its formatting, or
        // the old content again when a later step fails. That is one change,
        // unless somebody else changed the file in between.
        let last = changes
            .iter_mut()
            .rev()
            .find(|known| known.path == change.path);
        match last {
            Some(last) if last.after == change.before => last.after = change.after,
            _ => changes.push(change),
        }
    }

    fn report_changes(&self, for_result: bool) -> bool {
        let changes = std::mem::take(&mut *lock(&self.changes));
        let changed = |change: &Change| change.before != change.after;
        let protection_on = for_result
            && changes
                .iter()
                .any(|change| changed(change) && change.path.to_str().is_some())
            && self.reporter.protection_on();
        for change in changes.into_iter().filter(changed) {
            self.reporter.report(change.note(By::Tool, None));
        }
        protection_on
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.report_changes(false);
    }
}

thread_local! {
    static CURRENT: std::cell::RefCell<Option<Arc<Call>>> =
        const { std::cell::RefCell::new(None) };
}

fn current() -> Option<Arc<Call>> {
    CURRENT.with_borrow(Clone::clone)
}

/// Report the net file changes after the tool and its finalizer have finished.
/// A tool may have made real changes even when some steps failed.
pub fn finish_tool() -> bool {
    current().is_some_and(|call| call.report_changes(true))
}

/// Write down what this thread does to settings files, until it is dropped.
#[must_use]
pub struct Recording {
    previous: Option<Arc<Call>>,
    _same_thread: std::marker::PhantomData<*const ()>,
}

impl Recording {
    fn install(call: Option<Arc<Call>>) -> Self {
        Self {
            previous: CURRENT.replace(call),
            _same_thread: std::marker::PhantomData,
        }
    }

    /// Record a tool call whose notes go to `reporter`. `folder` is the
    /// personal settings folder ([`crate::settings_approval::settings_folder`]).
    pub fn start(reporter: Arc<dyn Reporter>, folder: PathBuf) -> Self {
        Self::install(Some(Arc::new(Call {
            folder,
            reporter,
            changes: Mutex::default(),
            command: Mutex::default(),
        })))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        CURRENT.set(self.previous.take());
    }
}

/// The recording of this thread, for another thread that finishes the call.
#[derive(Clone)]
pub struct Shared(Option<Arc<Call>>);

pub fn share() -> Shared {
    Shared(current())
}

impl Shared {
    pub fn install(self) -> Recording {
        Recording::install(self.0)
    }
}

/// A settings file that the running call is about to change. Without one of
/// the calls that say what the file holds now, nothing is written down: the
/// change failed.
#[must_use]
pub struct Watched {
    call: Arc<Call>,
    path: PathBuf,
    before: Option<Vec<u8>>,
}

/// Look at `path` right before it is changed. `None` for everything but a
/// settings file, and when no tool call is recorded.
/// Content tools that resolve a link before writing pass only its target here;
/// a project settings link cannot be named without the link's path.
pub fn watch(path: &Path) -> Option<Watched> {
    let call = current()?;
    let path = settings_file(&call.folder, path).or_else(|| project_settings_file(path))?;
    let before = read(&path).ok()?;
    Some(Watched { call, path, before })
}

impl Watched {
    fn holds(self, after: Option<Checksum>) {
        self.call.record(Change {
            path: self.path,
            before: self.before.as_deref().map(checksum),
            after,
        });
    }

    /// The file holds `bytes` now.
    pub fn wrote(self, bytes: &[u8]) {
        self.holds(Some(checksum(bytes)));
    }

    /// `bytes` were added at the end of the file.
    pub fn appended(self, bytes: &[u8]) {
        let mut whole = self.before.clone().unwrap_or_default();
        whole.extend_from_slice(bytes);
        self.wrote(&whole);
    }

    /// The file holds what it held before. A file that wasn't there is empty.
    pub fn left_as_it_was(self) {
        self.appended(&[]);
    }

    /// The file is gone.
    pub fn removed(self) {
        self.holds(None);
    }

    /// The name is a link now, and the file is what it leads to.
    pub fn became_link(self) {
        if let Ok(content) = read(&self.path) {
            self.holds(content.as_deref().map(checksum));
        }
    }
}

/// A file that gets another name, where one of the two is a settings file.
#[must_use]
pub struct Moving {
    from: Option<Watched>,
    to: Option<Watched>,
    content: Vec<u8>,
}

/// Look at `from` right before it is renamed to `to`.
pub fn watch_move(from: &Path, to: &Path) -> Option<Moving> {
    let (source, mut target) = (watch(from), watch(to));
    if source.is_none() && target.is_none() {
        return None;
    }
    if let (Some(source), Some(target)) = (&source, &mut target) {
        // Only the letter case changes, and the disk ignores that: the new
        // name still leads to the file under its old one.
        if source.path == target.path {
            target.path.set_file_name(to.file_name()?);
            target.before = None;
        }
    }
    let content = read(from).ok()??;
    Some(Moving {
        from: source,
        to: target,
        content,
    })
}

impl Moving {
    /// The file has only its new name now.
    pub fn moved(self) {
        if let Some(from) = self.from {
            from.removed();
        }
        if let Some(to) = self.to {
            to.wrote(&self.content);
        }
    }

    /// The file has the new name as well as the old one.
    pub fn linked(mut self) {
        self.from = None;
        self.moved();
    }
}

fn has_settings_ending(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ending| ending.eq_ignore_ascii_case("jsonc"))
}

/// The bytes of the file at `path`, following a link. `None` if nothing is
/// there, and an error if that can't be told.
fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn real(path: &Path) -> Option<PathBuf> {
    if crate::network_share::withheld(path) {
        return None;
    }
    let resolved = path.canonicalize().ok()?;
    Some(crate::path_identity::normalize_path(&resolved))
}

fn same(left: &Path, right: &Path) -> bool {
    crate::policy_path::same_permission_path(left, right)
}

/// The file in the personal settings folder that `path` leads to, spelled as the
/// service does: its name on the disk, in the folder that the service uses.
fn settings_file(folder: &Path, path: &Path) -> Option<PathBuf> {
    let name = settings_name(path)?;
    let folder_on_disk = real(folder)?;
    if has_settings_ending(path) && same(&real(path.parent()?)?, &folder_on_disk) {
        if let Some(name) = jsonc_name_on_disk(path, name) {
            return Some(folder.join(name));
        }
    }
    // The service recognizes the link's name, not the target's extension.
    linked_settings_file(folder, path)
}

fn settings_name(path: &Path) -> Option<&OsStr> {
    let name = path.file_name()?;
    // On Windows a colon names a stream inside another file.
    (!name.to_str()?.contains(':')).then_some(name)
}

fn jsonc_name_on_disk(path: &Path, name: &OsStr) -> Option<std::ffi::OsString> {
    // Case-insensitive disks can open the same file under another spelling.
    // For a symlink the settings file's name is the link's, not the target's.
    let is_file = std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
    let on_disk = if is_file { real(path) } else { None };
    let name = on_disk.as_deref().and_then(Path::file_name).unwrap_or(name);
    (Path::new(name).extension() == Some(OsStr::new("jsonc"))).then(|| name.to_os_string())
}

fn has_project_folder_name(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(".cortexkit"))
}

fn project_settings_folder(folder: &Path) -> Option<PathBuf> {
    // Most paths aren't settings. Check the name before touching the disk.
    if !has_project_folder_name(folder) {
        return None;
    }
    // Even a look at the folder signs in to a Windows network share.
    if crate::network_share::withheld(folder) {
        return None;
    }
    let resolved = match std::fs::symlink_metadata(folder) {
        // A project's first settings file: the command or tool is about to
        // make the folder, too.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            real(folder.parent()?)?.join(folder.file_name()?)
        }
        _ => real(folder)?,
    };
    (resolved.file_name() == Some(OsStr::new(".cortexkit"))).then_some(resolved)
}

fn project_settings_file(path: &Path) -> Option<PathBuf> {
    let name = settings_name(path)?;
    if !has_settings_ending(path) {
        return None;
    }
    let folder = project_settings_folder(path.parent()?)?;
    if crate::network_share::withheld(path) {
        return None;
    }
    Some(folder.join(jsonc_name_on_disk(path, name)?))
}

/// The settings file that is a link to `path`. People who keep their settings
/// somewhere else link each file into the settings folder.
fn linked_settings_file(folder: &Path, path: &Path) -> Option<PathBuf> {
    let target = real(path)?;
    let mut entries = std::fs::read_dir(folder).ok()?.flatten();
    entries.find_map(|entry| {
        let linked = entry.path();
        let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        (is_link
            && linked.extension() == Some(OsStr::new("jsonc"))
            && real(&linked).is_some_and(|leads_to| same(&leads_to, &target)))
        .then_some(linked)
    })
}

/// The checksum of each file that exists, or `None` for one that can't be read.
type Contents = BTreeMap<PathBuf, Option<Checksum>>;

fn look_at(files: impl IntoIterator<Item = PathBuf>) -> Contents {
    look_at_with(files, read)
}

fn look_at_with(
    files: impl IntoIterator<Item = PathBuf>,
    read: impl Fn(&Path) -> io::Result<Option<Vec<u8>>>,
) -> Contents {
    let mut contents = Contents::new();
    for path in files {
        match read(&path) {
            Ok(None) => {}
            Ok(Some(bytes)) => {
                contents.insert(path, Some(checksum(&bytes)));
            }
            Err(_) => {
                contents.insert(path, None);
            }
        }
    }
    contents
}

/// Every file in the personal settings folder.
fn look_at_all(folder: &Path) -> Option<Contents> {
    Some(look_at(settings_paths(folder, |_| true)?))
}

/// The selected settings files in one folder, if it can be listed safely.
fn settings_paths(folder: &Path, matches: impl Fn(&Path) -> bool) -> Option<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.ok()?.path();
        if path.extension() != Some(OsStr::new("jsonc")) || !matches(&path) {
            continue;
        }
        if files.len() == command::MAX_FILES {
            return None;
        }
        files.push(path);
    }
    Some(files)
}

#[cfg(test)]
mod tests;
