//! The paths `sandbox.read_deny` keeps out of one tool call's results.
//!
//! A tool that is given a path checks that path against the access policy.
//! This module is for the paths a tool finds by itself: entries of a folder
//! walk, files of a shared index, locations from a language server. Shared
//! index data keeps every file's text, because other checkouts and sessions
//! have other settings, so each answer leaves the denied files out.
//!
//! The setting is resolved once per call, on first use, the way the access
//! policy resolves it. After that a path is compared with prepared prefixes
//! and the file system isn't asked: each folder a walk or an index starts at
//! is resolved once, and the paths below it are compared by the part after
//! that folder. Walks and indexes never follow links, so nothing below such a
//! folder can lead somewhere else. [`ReadDeny::holds_target`] is for a path
//! that may be a link.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

mod live;
mod rules;
pub use live::{may_send, send_only_while, Live, SendGuard, Source, NOT_SENT};
pub use rules::RuleFilter;

/// The setting's paths for one call, and which of them the call met.
#[derive(Clone, Debug)]
pub struct ReadDeny {
    paths: Arc<Paths>,
    /// One flag per configured path: whether the call left it out of an
    /// answer. `None` for work that may outlive the reply.
    met: Option<Arc<[AtomicBool]>>,
    rules: Option<RuleFilter>,
}

#[derive(Debug)]
struct Paths {
    configured: Vec<PathBuf>,
    home: PathBuf,
    /// `None` when resolving them failed; every path is then left out.
    resolved: OnceLock<Option<Vec<PathBuf>>>,
    /// Folders whose place is known, the deepest first.
    roots: RwLock<Vec<(PathBuf, Arc<DeniedBelow>)>>,
}

/// The denied paths at or below one folder, relative to it.
#[derive(Debug, Default)]
pub struct DeniedBelow {
    /// The folder itself is denied, by this configured path.
    all: Option<usize>,
    below: Vec<Denied>,
}

#[derive(Debug)]
struct Denied {
    entry: usize,
    parts: PathBuf,
    /// `parts` with `/` separators, as an index names its files.
    member: Option<String>,
}

impl PartialEq for ReadDeny {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.paths, &other.paths)
            && self.rules == other.rules
            && match (&self.met, &other.met) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for ReadDeny {}

thread_local! {
    static CURRENT: RefCell<Option<ReadDeny>> = const { RefCell::new(None) };
}

/// Set by the read fence, which carries it to a call's helper threads.
#[doc(hidden)]
pub fn set_current(deny: Option<ReadDeny>) {
    CURRENT.with(|slot| *slot.borrow_mut() = deny);
}

/// The denied paths of the call on this thread; `None` when the setting is
/// empty or no call runs here.
pub fn current() -> Option<ReadDeny> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Whether the call on this thread must leave out `path`, a path a folder
/// walk or an index gave.
pub fn holds(path: &Path) -> bool {
    CURRENT.with(|slot| slot.borrow().as_ref().is_some_and(|deny| deny.holds(path)))
}

/// [`holds`] for a path that may be a link or lie behind one.
pub fn holds_target(path: &Path) -> bool {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|deny| deny.holds_target(path))
    })
}

/// [`holds`], and count the path for the reply's note.
pub fn leaves_out(path: &Path) -> bool {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|deny| deny.leaves_out(path))
    })
}

/// [`holds_target`], and count the path for the reply's note.
pub fn leaves_out_target(path: &Path) -> bool {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|deny| deny.leaves_out_target(path))
    })
}

/// A denied directory name cannot prune a walk: a later rule can allow a file
/// inside it. Configured sandbox folders still prune the whole subtree.
pub fn leaves_out_walk_entry(path: &Path, is_dir: bool) -> bool {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|deny| deny.leaves_out_walk_entry(path, is_dir))
    })
}

impl ReadDeny {
    /// `None` when nothing is configured.
    pub fn new(configured: &[PathBuf], home: &Path) -> Option<Self> {
        if configured.is_empty() {
            return None;
        }
        Some(Self::from_paths(configured, home))
    }

    fn from_paths(configured: &[PathBuf], home: &Path) -> Self {
        Self {
            paths: Arc::new(Paths {
                configured: configured.to_vec(),
                home: home.to_path_buf(),
                resolved: OnceLock::new(),
                roots: RwLock::default(),
            }),
            met: Some(configured.iter().map(|_| AtomicBool::new(false)).collect()),
            rules: None,
        }
    }

    pub fn with_rule_filter(configured: &[PathBuf], home: &Path, rules: RuleFilter) -> Self {
        let mut deny = Self::from_paths(configured, home);
        deny.rules = Some(rules);
        deny
    }

    pub fn rule_filter(&self) -> Option<&RuleFilter> {
        self.rules.as_ref()
    }

    /// What this call closes under `root`, including rules which cannot prune
    /// the root but may close individual files in it.
    pub fn applies_below(&self, root: &Path) -> bool {
        !self.below(root).is_empty() || self.rules.is_some()
    }

    /// The rule half of the same check, for an index whose own read gate
    /// already settles the configured sandbox folders.
    pub fn leaves_out_rule_member(&self, root: &Path, path: &[u8]) -> bool {
        self.rules.as_ref().is_some_and(|rules| {
            member_path(path).is_none_or(|path| rules.leaves_out_member(root, path))
        })
    }

    /// The setting this was made from.
    pub fn configured(&self) -> &[PathBuf] {
        &self.paths.configured
    }

    /// Whether this was made from the same setting.
    pub fn is_for(&self, configured: &[PathBuf]) -> bool {
        self.paths.configured == configured
    }

    /// The same paths, for work that may outlive the reply.
    pub fn uncounted(&self) -> Self {
        Self {
            paths: Arc::clone(&self.paths),
            met: None,
            rules: self.rules.as_ref().map(RuleFilter::uncounted),
        }
    }

    /// How many configured paths the call left out of an answer.
    pub fn count(&self) -> usize {
        self.met.as_ref().map_or(0, |met| {
            met.iter().filter(|met| met.load(Ordering::Relaxed)).count()
        })
    }

    pub fn holds(&self, path: &Path) -> bool {
        self.entry_of(path).is_some() || self.rules.as_ref().is_some_and(|rules| rules.holds(path))
    }

    /// Some index lanes count configured folders separately from candidates.
    /// Leave that accounting in place while counting the files rules omit.
    pub fn holds_and_notes_rules(&self, path: &Path) -> bool {
        self.entry_of(path).is_some()
            || self
                .rules
                .as_ref()
                .is_some_and(|rules| rules.leaves_out(path))
    }

    pub fn holds_walk_entry(&self, path: &Path, is_dir: bool) -> bool {
        self.entry_of(path).is_some()
            || (!is_dir && self.rules.as_ref().is_some_and(|rules| rules.holds(path)))
    }

    pub fn holds_target(&self, path: &Path) -> bool {
        self.check_target(path, false)
    }

    pub fn leaves_out(&self, path: &Path) -> bool {
        self.leaves_out_walk_entry(path, false)
    }

    pub fn leaves_out_walk_entry(&self, path: &Path, is_dir: bool) -> bool {
        self.entry_of(path)
            .inspect(|entry| self.note(*entry))
            .is_some()
            || (!is_dir
                && self
                    .rules
                    .as_ref()
                    .is_some_and(|rules| rules.leaves_out(path)))
    }

    pub fn leaves_out_target(&self, path: &Path) -> bool {
        self.check_target(path, true)
    }

    pub fn holds_walk_root(&self, path: &Path) -> bool {
        self.entry_of(path).is_some() || self.below(path).denies_root()
    }

    fn check_target(&self, path: &Path, count: bool) -> bool {
        let sandbox = self.entry_of(path).or_else(|| self.entry_of_target(path));
        if let Some(entry) = sandbox {
            if count {
                self.note(entry);
            }
            return true;
        }
        self.rules.as_ref().is_some_and(|rules| {
            let target = crate::bounded_io::with_private_read_diagnostics(|| {
                self.paths.resolve(path.to_path_buf(), |path| {
                    crate::policy_path::policy_path(&path)
                })
            });
            target.is_none_or(|target| rules.check_alias(path, &target, count))
        })
    }

    /// Count the configured path numbered `entry` for the reply's note.
    pub fn note(&self, entry: usize) {
        if let Some(met) = self.met.as_ref().and_then(|met| met.get(entry)) {
            met.store(true, Ordering::Relaxed);
        }
    }

    /// The denied paths at or below `root`, whose links are followed once.
    pub fn below(&self, root: &Path) -> Arc<DeniedBelow> {
        #[cfg(windows)]
        let root = &crate::path_identity::normalize_path(root);
        if let Some((_, below)) = self.roots().iter().find(|(known, _)| known == root) {
            return Arc::clone(below);
        }
        let below = Arc::new(self.paths.resolve_below(root));
        let mut roots = self
            .paths
            .roots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let depth = root.components().count();
        let at = roots.partition_point(|(known, _)| known.components().count() >= depth);
        roots.insert(at, (root.to_path_buf(), Arc::clone(&below)));
        below
    }

    fn roots(&self) -> std::sync::RwLockReadGuard<'_, Vec<(PathBuf, Arc<DeniedBelow>)>> {
        self.paths
            .roots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn entry_of(&self, path: &Path) -> Option<usize> {
        if self.configured().is_empty() {
            return None;
        }
        #[cfg(windows)]
        let path = &crate::windows_path::normalize_windows_path(path);
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return self.entry_of_target(path);
        }
        if let Some((root, below)) = self.roots().iter().find(|(root, _)| path.starts_with(root)) {
            return below.entry_of(path.strip_prefix(root).ok()?);
        }
        // A path below no folder seen so far. Its own folder is resolved
        // once, for this path and the others in it.
        let folder = path.parent()?;
        self.below(folder)
            .entry_of(Path::new(path.file_name().unwrap_or_default()))
    }

    fn entry_of_target(&self, path: &Path) -> Option<usize> {
        if self.configured().is_empty() {
            return None;
        }
        let target = self.paths.resolve(path.to_path_buf(), |path| {
            crate::policy_path::policy_path(&path)
        });
        match (self.paths.resolved(), target) {
            (Some(denied), Some(target)) => denied
                .iter()
                .position(|denied| crate::policy_path::contains_resolved(&target, denied)),
            _ => Some(0),
        }
    }
}

impl Paths {
    /// File system work for a call that has an I/O budget keeps to it.
    fn resolve<T: Send + 'static, R: Send + 'static>(
        &self,
        value: T,
        work: impl FnOnce(T) -> R + Send + 'static,
    ) -> Option<R> {
        if crate::bounded_io::current().is_some() {
            crate::bounded_io::run(Path::new("."), None, move |_| Ok(work(value))).ok()
        } else {
            Some(work(value))
        }
    }

    fn resolved(&self) -> Option<&[PathBuf]> {
        self.resolved
            .get_or_init(|| {
                let written = self
                    .configured
                    .iter()
                    .map(|path| expand_home(path, &self.home))
                    .collect::<Vec<_>>();
                self.resolve(written, |written| {
                    written
                        .iter()
                        .map(|path| crate::policy_path::policy_path(path))
                        .collect()
                })
            })
            .as_deref()
    }

    fn resolve_below(&self, root: &Path) -> DeniedBelow {
        if self.configured.is_empty() {
            return DeniedBelow::default();
        }
        let root = self.resolve(root.to_path_buf(), |root| {
            crate::policy_path::policy_path(&root)
        });
        let (Some(denied), Some(root)) = (self.resolved(), root) else {
            return DeniedBelow {
                all: Some(0),
                below: Vec::new(),
            };
        };
        let depth = root.components().count();
        DeniedBelow {
            all: denied
                .iter()
                .position(|denied| crate::policy_path::contains_resolved(&root, denied)),
            below: denied
                .iter()
                .enumerate()
                .filter(|(_, denied)| crate::policy_path::contains_resolved(denied, &root))
                .map(|(entry, denied)| {
                    let parts = denied.components().skip(depth).collect::<PathBuf>();
                    let member = parts
                        .iter()
                        .map(OsStr::to_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|parts| parts.join("/"));
                    Denied {
                        entry,
                        parts,
                        member,
                    }
                })
                .collect(),
        }
    }
}

impl DeniedBelow {
    /// Whether nothing at or below the folder is denied.
    pub fn is_empty(&self) -> bool {
        self.all.is_none() && self.below.is_empty()
    }

    /// Whether the folder itself is denied, and everything in it.
    pub fn denies_root(&self) -> bool {
        self.all.is_some()
    }

    /// The configured path that denies `path`, which is relative to the
    /// folder.
    pub fn entry_of(&self, path: &Path) -> Option<usize> {
        self.all.or_else(|| {
            self.below
                .iter()
                .find(|denied| {
                    let mut parts = path.iter();
                    denied
                        .parts
                        .iter()
                        .all(|denied| parts.next().is_some_and(|part| same_name(part, denied)))
                })
                .map(|denied| denied.entry)
        })
    }

    /// [`Self::entry_of`] for a path as an index names it, with `/`
    /// separators.
    pub fn entry_of_member(&self, path: &[u8]) -> Option<usize> {
        if self.is_empty() {
            return None;
        }
        if self.all.is_none() && path.is_ascii() {
            // Compare the bytes without splitting the path into its parts.
            return self
                .below
                .iter()
                .find(|denied| match &denied.member {
                    Some(member) if member.is_ascii() => {
                        let member = member.as_bytes();
                        path.len() >= member.len()
                            && same_ascii(&path[..member.len()], member)
                            && path.get(member.len()).is_none_or(|next| *next == b'/')
                    }
                    // A name with other letters isn't equal to an ASCII one
                    // byte for byte, but macOS can still read it as the same.
                    _ => member_path(path).is_some_and(|path| {
                        let mut parts = path.iter();
                        denied
                            .parts
                            .iter()
                            .all(|denied| parts.next().is_some_and(|part| same_name(part, denied)))
                    }),
                })
                .map(|denied| denied.entry);
        }
        match member_path(path) {
            Some(path) => self.entry_of(path),
            None => self.all.or(self.below.first().map(|denied| denied.entry)),
        }
    }

    /// Each denied path below the folder, relative to it, with `/`
    /// separators, and its number.
    pub fn members(&self) -> impl Iterator<Item = (usize, &str)> {
        self.below
            .iter()
            .filter_map(|denied| Some((denied.entry, denied.member.as_deref()?)))
    }
}

#[cfg(unix)]
fn member_path(path: &[u8]) -> Option<&Path> {
    Some(Path::new(
        <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path),
    ))
}

#[cfg(not(unix))]
fn member_path(path: &[u8]) -> Option<&Path> {
    std::str::from_utf8(path).ok().map(Path::new)
}

#[cfg(any(windows, target_os = "macos"))]
fn same_ascii(left: &[u8], right: &[u8]) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn same_ascii(left: &[u8], right: &[u8]) -> bool {
    left == right
}

/// Whether two file names are the same to the access policy, as
/// [`crate::policy_path::contains_resolved`] compares them. That comparison
/// asks the operating system about case and accents, which plain ASCII names
/// don't need.
fn same_name(left: &OsStr, right: &OsStr) -> bool {
    let (left_bytes, right_bytes) = (left.as_encoded_bytes(), right.as_encoded_bytes());
    if left_bytes.is_ascii() && right_bytes.is_ascii() {
        return same_ascii(left_bytes, right_bytes);
    }
    crate::policy_path::contains_resolved(Path::new(left), Path::new(right))
}

/// The home folder that `~` in the setting stands for.
pub fn home_folder() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// `path` with a leading `~` replaced by the home folder.
pub fn expand_home(path: &Path, home: &Path) -> PathBuf {
    let mut components = path.components();
    if components
        .next()
        .is_some_and(|part| part.as_os_str() == "~")
    {
        components.fold(home.to_path_buf(), |path, part| path.join(part))
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
#[path = "read_deny_tests.rs"]
mod tests;
