//! Whether the person has to approve a change of a CortexKit settings file
//! before it takes effect ("settings approval"), and what AFT does differently
//! while that is so.
//!
//! The CortexKit service holds a change of a module's settings file back until
//! the person has approved it. The person is asked about the change itself, so
//! a file tool doesn't ask for permission to write there as well: see
//! [`ToolCall`]. Other files in the settings folder count as soon as they are
//! written and keep the permission. And AFT leaves the user's settings file
//! alone instead of moving old names in it to their current ones: see
//! [`keeps_user_file`].

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

/// The service's answer to whether settings approval is on.
pub trait SettingsApproval: Send + Sync {
    /// Project protection reported by `config.status` on the local service client connection.
    fn project_settings_protected(&self) -> Option<bool> {
        None
    }

    /// What the service last announced. False while nothing is known.
    fn announced_on(&self) -> bool;

    /// Ask the service now whether approval is on and it holds back a change
    /// of `file`, a file name in the settings folder. Blocks for at most a
    /// second. No answer, a refusal or an answer that doesn't say so is false.
    fn holds_back(&self, file: &str) -> bool;
}

/// What the running tool may do with a settings file it needs no permission
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// Create and change files.
    Write,
    /// Put files back, and remove one that the undone edit created.
    Undo,
}

struct Admitted {
    path: PathBuf,
    folder: PathBuf,
    tool: Tool,
    approval: Arc<dyn SettingsApproval>,
    /// The call created this file, so it may remove it again when it fails.
    created: AtomicBool,
}

struct Call {
    approval: Arc<dyn SettingsApproval>,
    folder: PathBuf,
    tool: Tool,
    /// While above zero, every path needs the usual permission.
    paused: usize,
    admitted: Vec<Arc<Admitted>>,
}

thread_local! {
    static CALL: std::cell::RefCell<Option<Call>> = const { std::cell::RefCell::new(None) };
}

/// The settings files that running calls may write without a permission, on
/// any thread. A writer looks here and not at its own thread, so a write that
/// a tool hands to another thread is checked as well.
static ADMITTED: LazyLock<Mutex<HashMap<PathBuf, Vec<Arc<Admitted>>>>> =
    LazyLock::new(Mutex::default);

fn admitted_files() -> MutexGuard<'static, HashMap<PathBuf, Vec<Arc<Admitted>>>> {
    ADMITTED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// While this is held, file tools on this thread need no permission for a
/// settings file directly in `folder` if the service holds its changes back.
/// Install it only around a call that could ask the person for a permission.
#[must_use]
pub struct ToolCall {
    previous: Option<Call>,
    _same_thread: std::marker::PhantomData<*const ()>,
}

impl ToolCall {
    pub fn enter(approval: Arc<dyn SettingsApproval>, folder: PathBuf, tool: Tool) -> Self {
        let call = Call {
            approval,
            folder,
            tool,
            paused: 0,
            admitted: Vec::new(),
        };
        Self {
            previous: CALL.with(|slot| slot.replace(Some(call))),
            _same_thread: std::marker::PhantomData,
        }
    }
}

impl Drop for ToolCall {
    fn drop(&mut self) {
        let call = CALL.with(|slot| slot.replace(self.previous.take()));
        let mut files = admitted_files();
        for admitted in call.into_iter().flat_map(|call| call.admitted) {
            if let Some(entries) = files.get_mut(&admitted.path) {
                entries.retain(|entry| !Arc::ptr_eq(entry, &admitted));
                if entries.is_empty() {
                    files.remove(&admitted.path);
                }
            }
        }
    }
}

/// Keep the usual permission for the paths checked on this thread until the
/// guard is dropped, for a step that deletes a file or moves it away.
#[must_use]
pub struct UsualPermission(std::marker::PhantomData<*const ()>);

pub fn usual_permission() -> UsualPermission {
    CALL.with(|slot| {
        if let Some(call) = slot.borrow_mut().as_mut() {
            call.paused += 1;
        }
    });
    UsualPermission(std::marker::PhantomData)
}

impl Drop for UsualPermission {
    fn drop(&mut self) {
        CALL.with(|slot| {
            if let Some(call) = slot.borrow_mut().as_mut() {
                call.paused = call.paused.saturating_sub(1);
            }
        });
    }
}

/// Whether the call on this thread may write `path`, a resolved path that
/// would otherwise need the person's permission, without asking for it.
/// Every write of it is checked again by [`before_write`].
pub fn admit(path: &Path) -> bool {
    let Some((approval, folder, tool)) = CALL.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|call| call.paused == 0)
            .map(|call| (Arc::clone(&call.approval), call.folder.clone(), call.tool))
    }) else {
        return false;
    };
    if !held_back(&*approval, path, &folder) {
        return false;
    }
    let admitted = Arc::new(Admitted {
        path: path.to_path_buf(),
        folder,
        tool,
        approval,
        created: AtomicBool::new(false),
    });
    CALL.with(|slot| {
        let mut slot = slot.borrow_mut();
        let call = slot.as_mut().expect("the call read above");
        // One entry for each file of a call, however often it is checked.
        if !call.admitted.iter().any(|entry| entry.path == path) {
            call.admitted.push(Arc::clone(&admitted));
            admitted_files()
                .entry(admitted.path.clone())
                .or_default()
                .push(admitted);
        }
    });
    true
}

/// Whether a change of `path` waits for the person's approval, asked anew.
fn held_back(approval: &dyn SettingsApproval, path: &Path, folder: &Path) -> bool {
    approval.announced_on()
        && settings_file_name(path, folder).is_some_and(|name| approval.holds_back(&name))
}

/// Settings files of modules whose OpenCode and Pi plugins read the file
/// themselves, past the service. A change counts there without any approval, so
/// it needs the usual permission. Take a name out when its plugin stops that.
const PLUGIN_MODULES: [&str; 2] = ["aft", "magic-context"];

/// The name of `path` as the disk has it, if it is a file directly in the
/// settings folder whose name ends in `.jsonc`, or could be created as one. A
/// link is not, and neither is a file with a second name, because its content
/// may belong somewhere else.
///
/// `<module>.jsonc` and `<module>.module.jsonc` keep the usual permission for
/// modules with old plugins. Creating the module-only file would change what
/// the module reads the next time it starts.
fn settings_file_name(path: &Path, folder: &Path) -> Option<String> {
    // Where the disk ignores letter case, `Foo.jsonc` opens `foo.jsonc`. The
    // service spells a module in one way, so use the name of the real file.
    let real = path.canonicalize();
    let name = real.as_deref().unwrap_or(path).file_name()?.to_str()?;
    // On Windows a colon names a stream inside another file.
    let stem = name
        .strip_suffix(".jsonc")
        .filter(|stem| !stem.is_empty())?;
    let module = stem
        .rsplit_once('.')
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case("module"))
        .map_or(stem, |(module, _)| module);
    if name.contains(':')
        || PLUGIN_MODULES
            .iter()
            .any(|id| module.eq_ignore_ascii_case(id))
    {
        return None;
    }
    // Both are resolved again on every call, so a folder that was replaced by
    // a link in the meantime no longer matches.
    let resolve = |path: &Path| {
        let resolved = path.canonicalize().ok()?;
        Some(crate::path_identity::normalize_path(&resolved))
    };
    if !crate::policy_path::same_permission_path(&resolve(path.parent()?)?, &resolve(folder)?) {
        return None;
    }
    let plain = match crate::file_identity::symlink_metadata_with_link_count(path) {
        Ok((metadata, links)) => metadata.is_file() && links == 1,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    plain.then(|| name.to_owned())
}

/// The running calls that may write `path` without a permission.
fn entries_for(path: &Path) -> Vec<Arc<Admitted>> {
    let files = admitted_files();
    if files.is_empty() {
        return Vec::new();
    }
    if let Some(entries) = files.get(path) {
        return entries.clone();
    }
    drop(files);
    // Another spelling of the same place, or a link that replaced the file.
    let resolved = crate::policy_path::policy_path(path);
    let entry = path
        .parent()
        .zip(path.file_name())
        .map(|(parent, name)| crate::policy_path::policy_path(parent).join(name));
    let files = admitted_files();
    files
        .iter()
        .filter(|(admitted, _)| {
            crate::policy_path::same_permission_path(&resolved, admitted)
                || entry
                    .as_ref()
                    .is_some_and(|entry| crate::policy_path::same_permission_path(entry, admitted))
        })
        .flat_map(|(_, entries)| entries.iter().cloned())
        .collect()
}

fn refused(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("path '{}' needs outside-access permission", path.display()),
    )
}

/// Call this right before the new content of `path` takes effect, after
/// everything else that can fail or take time. For a settings file that a
/// running call writes without a permission, it asks the service once more
/// whether it holds a change of this file back, and fails otherwise. It does
/// nothing for any other file.
///
/// The person can still switch approval off between the service's answer and
/// the rename or write that follows: the service's state and the file can't be
/// changed in one step. Only the caller's position keeps that gap small.
pub fn before_write(path: &Path) -> io::Result<()> {
    for admitted in entries_for(path) {
        if !held_back(&*admitted.approval, &admitted.path, &admitted.folder) {
            return Err(refused(path));
        }
        if !admitted.path.exists() {
            admitted.created.store(true, Ordering::Release);
        }
    }
    Ok(())
}

/// Like [`before_write`], for removing `path`. Only undo may do that, and a
/// call that takes back a file it has just created.
pub fn before_remove(path: &Path) -> io::Result<()> {
    for admitted in entries_for(path) {
        if admitted.tool != Tool::Undo && !admitted.created.load(Ordering::Acquire) {
            return Err(refused(path));
        }
        before_write(&admitted.path)?;
    }
    Ok(())
}

/// Fails for a settings file that a running call writes without a permission.
/// Call it before putting a link in the place of `path`.
pub fn before_link(path: &Path) -> io::Result<()> {
    if is_admitted(path) {
        return Err(refused(path));
    }
    Ok(())
}

pub fn is_admitted(path: &Path) -> bool {
    !entries_for(path).is_empty()
}

/// The folder that holds the settings files of all CortexKit modules.
pub fn settings_folder() -> PathBuf {
    PathBuf::from(cortexkit_store_types::resolve_config_home()).join("cortexkit")
}

/// Whether the automatic rewrite of the user's settings file is allowed.
struct UserFile(AtomicU8);

impl UserFile {
    const REWRITE: u8 = 0;
    const KEEP: u8 = 1;
    /// This process isn't the service's module, so it treats the user's file
    /// as it always did.
    const NO_SERVICE: u8 = 2;

    fn expect_service(&self) {
        self.0.store(Self::KEEP, Ordering::Release);
    }

    fn note(&self, on: Option<bool>) {
        if self.0.load(Ordering::Acquire) == Self::NO_SERVICE {
            return;
        }
        let state = if on == Some(false) {
            Self::REWRITE
        } else {
            Self::KEEP
        };
        self.0.store(state, Ordering::Release);
    }

    fn keeps(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::KEEP
    }
}

static USER_FILE: UserFile = UserFile(AtomicU8::new(UserFile::NO_SERVICE));

/// Leave the user's settings file alone until the service has said whether
/// settings approval is on. Call it when the process starts as the service's
/// module, before it reads that file.
pub fn expect_service() {
    USER_FILE.expect_service();
}

/// Record what the service said: `Some(on)`, or `None` when that is unknown.
/// Without [`expect_service`] this has no effect.
pub fn note_service_state(on: Option<bool>) {
    USER_FILE.note(on);
}

/// Whether AFT must leave the user's settings file as it is because settings
/// approval is on, or may be on. Old names are then moved to their current
/// ones only in the text that AFT has read.
pub fn keeps_user_file() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(keep) = KEEP_FOR_TEST.with(std::cell::Cell::get) {
        return keep;
    }
    USER_FILE.keeps()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static KEEP_FOR_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Run `work` as if the service had said that settings approval is `on`.
#[cfg(any(test, feature = "test-support"))]
pub fn with_approval_for_test<T>(on: Option<bool>, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            KEEP_FOR_TEST.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(KEEP_FOR_TEST.with(|slot| slot.replace(Some(on != Some(false)))));
    work()
}

/// An answer that a test sets, counting how often the service was asked.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct FixedApproval {
    pub announced: AtomicBool,
    /// The answer to a question. Off also stands for no answer.
    pub answer: AtomicBool,
    /// The files that the service holds back; `None` for all of them.
    pub files: Option<Vec<&'static str>>,
    pub asked: std::sync::atomic::AtomicUsize,
}

#[cfg(any(test, feature = "test-support"))]
impl FixedApproval {
    pub fn new(announced: bool, answer: bool) -> Arc<Self> {
        Arc::new(Self {
            announced: AtomicBool::new(announced),
            answer: AtomicBool::new(answer),
            ..Self::default()
        })
    }

    /// Approval is on, and the service holds back only these files.
    pub fn holding(files: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            announced: AtomicBool::new(true),
            answer: AtomicBool::new(true),
            files: Some(files.to_vec()),
            ..Self::default()
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SettingsApproval for FixedApproval {
    fn announced_on(&self) -> bool {
        self.announced.load(Ordering::Acquire)
    }

    fn holds_back(&self, file: &str) -> bool {
        self.asked.fetch_add(1, Ordering::AcqRel);
        self.answer.load(Ordering::Acquire)
            && self
                .files
                .as_ref()
                .is_none_or(|files| files.contains(&file))
    }
}

#[cfg(test)]
mod tests;
