//! grep and glob, read from the data layer.
//!
//! When the process runs the data layer and the root's view has a ready text
//! plane, grep and glob list the checkout's files from the view instead of
//! from today's trigram index. Only where the files come from changes: grep
//! takes its candidates from [`CheckoutView::text_candidates`] and projects them
//! into a [`SearchIndexSnapshot`] that verifies each candidate on disk. Glob
//! uses the view's paths and modification times; its single-checkout page
//! needs only the rows that its presence check could examine.
//!
//! For paths changed since publication, the checkout's live membership
//! decides which paths are eligible. An eligible file has its current
//! modification time; it is left out if it is now a symlink or a folder.
//! If a file disappears from disk but remains in the checkout view's
//! membership, it stays listed so the reply can report it missing.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aft_store::checkout::{PathKind, PathRecord};
use aft_store::text::{plan_pattern, Query, Scope};

use crate::data_layer::checkout::{CheckoutView, DataError};
use crate::data_layer::host::{IndexHost, TextSource, TextView};
use crate::data_layer::read_fence::read_deny::{self, DeniedBelow};
use crate::data_layer::runtime::MissingSourceRepair;
use crate::pattern_compile::CompiledPattern;
use crate::search_index::{FileEntry, PathFilters, SearchIndexSnapshot, DEFAULT_MAX_FILE_SIZE};

/// The data layer's view of this root, when grep and glob may answer from
/// it: the process runs the data layer, the checkout has published, and its
/// text plane covers every path.
#[doc(hidden)]
pub fn ready_view(ctx: &(impl IndexHost + ?Sized)) -> Option<CheckoutView> {
    match text_view(ctx) {
        TextView::Ready(source) => Some(source.view),
        _ => None,
    }
}

pub(crate) fn text_view(ctx: &(impl IndexHost + ?Sized)) -> TextView {
    #[cfg(any(test, feature = "test-support"))]
    if test_hooks::today_only() {
        return TextView::Unavailable;
    }
    ctx.text_view()
}

/// A grep pattern with the trigram query that finds its candidate files. The
/// query is the same for every checkout, so one request plans it once however
/// many views it reads, and not at all when it reads none.
#[doc(hidden)]
pub struct CandidatePlan<'p> {
    pattern: &'p CompiledPattern,
    query: OnceLock<Query>,
}

impl<'p> CandidatePlan<'p> {
    #[doc(hidden)]
    pub fn new(pattern: &'p CompiledPattern) -> Self {
        Self {
            pattern,
            query: OnceLock::new(),
        }
    }

    fn query(&self) -> &Query {
        self.query.get_or_init(|| {
            #[cfg(any(test, feature = "test-support"))]
            test_hooks::note_plan();
            // A pattern the planner cannot parse still has candidates: every
            // file in scope, which the search reads and checks.
            plan_pattern(
                &self.pattern.raw_pattern_for_trigrams(),
                self.pattern.case_insensitive(),
            )
            .unwrap_or(Query::All)
        })
    }
}

/// One search root inside a view's checkout, and the checkout's files under
/// it as they are now.
#[doc(hidden)]
pub struct ViewScope {
    view: CheckoutView,
    close_cortexkit_data: bool,
    /// What `sandbox.read_deny` keeps out of this answer; `None` when it
    /// names nothing in the checkout.
    denied: Option<Arc<DeniedMembers>>,
    repair: Option<MissingSourceRepair>,
    /// The root as a checkout path, `/`-separated; empty for the whole
    /// checkout.
    relative: Vec<u8>,
    /// Each path in scope changed since the publication, as it is on disk
    /// now.
    changed: BTreeMap<Vec<u8>, OnDisk>,
}

/// A changed path as it is on disk now.
#[derive(Clone, Copy, Debug)]
enum OnDisk {
    /// A regular file, with its size and modification time.
    File(u64, SystemTime),
    /// No file, though the change recorded one: it went after the change
    /// was recorded. It stays listed, so a reply that reads it says it was
    /// not on disk, as today's replies do for a file their index lists.
    Stale,
    /// Never listed: the change recorded a deletion, or the path is now a
    /// symlink or a folder, which today's index never lists as a file.
    Absent,
}

impl ViewScope {
    /// `search_root` as a scope of `view`, or `None` when it is outside the
    /// view's checkout.
    #[doc(hidden)]
    pub fn of(view: CheckoutView, search_root: &Path) -> Option<Self> {
        Self::for_paths(view, search_root, |_| true)
    }

    pub(crate) fn for_documents(
        view: CheckoutView,
        search_root: &Path,
        scans: bool,
    ) -> Option<Self> {
        Self::for_paths(view, search_root, |path| {
            document_format(path, scans).is_some()
        })
    }

    fn for_paths(
        view: CheckoutView,
        search_root: &Path,
        accept: impl Fn(&[u8]) -> bool,
    ) -> Option<Self> {
        let relative = checkout_path(view.root(), search_root)?;
        let root = view.root().to_path_buf();
        let close_cortexkit_data = crate::project_content::closes_cortexkit_data();
        let denied = denied_below(&view, |member| in_scope(&relative, member));
        let changed = view
            .changed_paths()
            .into_iter()
            .filter(|path| in_scope(&relative, path))
            .filter(|path| accept(path))
            .filter(|path| admits_data_path(close_cortexkit_data, &root, path))
            .filter(|path| admits_member(denied.as_deref(), path))
            .map(|path| {
                // The scan that supplies grep's candidates also records membership.
                // A newly ignored file is no longer a member even if it still exists.
                let now = if view.current_state().get(&path).is_none() {
                    OnDisk::Absent
                } else {
                    match absolute(&root, &path).map(std::fs::symlink_metadata) {
                        Some(Ok(metadata)) if metadata.is_file() => {
                            OnDisk::File(metadata.len(), metadata.modified().unwrap_or(UNIX_EPOCH))
                        }
                        Some(Ok(_)) => OnDisk::Absent,
                        _ => OnDisk::Stale,
                    }
                };
                (path, now)
            })
            .collect();
        #[cfg(any(test, feature = "test-support"))]
        test_hooks::note_answer();
        Some(Self {
            view,
            close_cortexkit_data,
            denied,
            repair: None,
            relative,
            changed,
        })
    }

    pub(crate) fn for_source(source: &TextSource, search_root: &Path) -> Option<Self> {
        let mut scope = Self::of(source.view.clone(), search_root)?;
        scope.repair = Some(source.checkout.missing_source_repair());
        Some(scope)
    }

    /// Whether the scope is the whole checkout, which always answers from
    /// the view, even when it holds no file.
    #[doc(hidden)]
    pub fn is_whole_checkout(&self) -> bool {
        self.relative.is_empty()
    }

    /// Whether any file of the checkout is in scope now.
    #[doc(hidden)]
    pub fn has_files(&self) -> bool {
        self.files().next().is_some()
    }

    /// Whether any file in scope passes `filters`, which match paths
    /// relative to the checkout root.
    pub(crate) fn has_files_matching(&self, filters: &PathFilters) -> bool {
        let root = self.view.root();
        self.files()
            .filter_map(|(path, _, _)| absolute(root, path))
            .any(|path| filters.matches(root, &path))
    }

    /// grep's candidate files for `pattern`, every file in scope that may
    /// match it, as a snapshot that reads each one.
    ///
    /// # Errors
    ///
    /// When the view's text plane cannot be read.
    #[doc(hidden)]
    pub fn candidates(&self, pattern: &CompiledPattern) -> Result<SearchIndexSnapshot, DataError> {
        self.candidates_for(&CandidatePlan::new(pattern))
    }

    /// [`Self::candidates`] with a plan the request shares between views.
    ///
    /// # Errors
    ///
    /// When the view's text plane cannot be read.
    pub(crate) fn candidates_for(
        &self,
        plan: &CandidatePlan<'_>,
    ) -> Result<SearchIndexSnapshot, DataError> {
        let state = self.view.state();
        // A root that names one file searches it alone: the planner is
        // asked about the file's folder, and only the file is kept.
        let names_file = !self.relative.is_empty()
            && (state.position(&self.relative).is_some()
                || matches!(self.changed.get(&self.relative), Some(OnDisk::File(..))));
        let folder = if names_file {
            self.relative
                .iter()
                .rposition(|byte| *byte == b'/')
                .map_or(&[][..], |slash| &self.relative[..slash])
        } else {
            &self.relative
        };
        let scope = if folder.is_empty() {
            Scope::All
        } else {
            Scope::Directory(folder)
        };
        let files = self
            .view
            .text_candidates(plan.query(), scope)?
            .into_iter()
            .filter(|path| in_scope(&self.relative, path))
            .filter(|path| admits_data_path(self.close_cortexkit_data, self.view.root(), path))
            .filter(|path| admits_member(self.denied.as_deref(), path))
            .filter_map(|path| {
                let (size, modified) = match self.changed.get(&path) {
                    Some(OnDisk::File(size, modified)) => (*size, *modified),
                    // The read fails and the reply says it was not on disk.
                    Some(OnDisk::Stale) => (0, UNIX_EPOCH),
                    Some(OnDisk::Absent) => return None,
                    None => {
                        let record = state.get(&path)?;
                        (record.stat.size, modified_at(record.stat.mtime_ns))
                    }
                };
                self.entry(&path, size, modified)
            });
        Ok(self
            .snapshot(files)
            .with_missing_source_repair(self.repair.clone()))
    }

    /// Every file in scope with its modification time, without a search snapshot.
    #[doc(hidden)]
    pub fn listing_rows(&self) -> impl Iterator<Item = (PathBuf, SystemTime)> + '_ {
        self.files().filter_map(|(path, _, modified)| {
            absolute(self.view.root(), path).map(|path| (path, modified))
        })
    }

    pub(crate) fn document_rows(
        &self,
        scans: bool,
    ) -> impl Iterator<Item = (PathBuf, SystemTime)> + '_ {
        let root = self.view.root();
        let published = self
            .view
            .published_documents()
            .iter()
            .filter_map(move |&position| {
                let record = &self.view.state().paths()[position];
                let path = record.path.as_slice();
                if !in_scope(&self.relative, path)
                    || self.changed.contains_key(path)
                    || (!scans && document_format(path, false).is_none())
                    || !admits_data_path(self.close_cortexkit_data, root, path)
                    || !admits_member(self.denied.as_deref(), path)
                {
                    return None;
                }
                Some((absolute(root, path)?, modified_at(record.stat.mtime_ns)))
            });
        published.chain(self.changed.iter().filter_map(|(path, now)| {
            let OnDisk::File(_, modified) = now else {
                return None;
            };
            Some((absolute(root, path)?, *modified))
        }))
    }

    /// A named folder can be newer than the checkout's view. In that case the
    /// view can't say whether the folder has documents, even when it has none.
    pub(crate) fn covers_directory(&self) -> bool {
        self.is_whole_checkout()
            || !self
                .view
                .current_state()
                .directory(&self.relative)
                .is_empty()
    }

    /// Every file in scope, as a snapshot for glob to list.
    #[doc(hidden)]
    pub fn listing(&self) -> SearchIndexSnapshot {
        self.snapshot(
            self.files()
                .filter_map(|(path, size, modified)| self.entry(path, size, modified)),
        )
    }

    fn snapshot(&self, files: impl Iterator<Item = FileEntry>) -> SearchIndexSnapshot {
        SearchIndexSnapshot::from_verified_rows(
            self.view.root(),
            DEFAULT_MAX_FILE_SIZE,
            files.map(|file| (file, None)),
        )
    }

    fn entry(&self, path: &[u8], size: u64, modified: SystemTime) -> Option<FileEntry> {
        let path = absolute(self.view.root(), path)?;
        // An indexed file can have become a link that leads out of the
        // confined root since.
        if crate::data_layer::read_fence::refuses(&path) {
            return None;
        }
        Some(FileEntry {
            path,
            size,
            modified,
            content_hash: crate::cache_freshness::zero_hash(),
        })
    }

    /// The files in scope with their sizes and modification times: the
    /// published files not changed since, then the changed paths that are
    /// files now or went without a recorded change. Symlinks are left out,
    /// as today's index walk never lists one.
    fn files(&self) -> impl Iterator<Item = (&[u8], u64, SystemTime)> {
        let state = self.view.state();
        let range = if self.relative.is_empty() {
            0..state.paths().len()
        } else if let Some(index) = state.position(&self.relative) {
            index..index + 1
        } else {
            state.directory(&self.relative)
        };
        let published = state.paths()[range]
            .iter()
            .filter(|record| record.kind != PathKind::Symlink)
            .filter(|record| !self.changed.contains_key(record.path.as_slice()))
            .filter(|record| {
                admits_data_path(self.close_cortexkit_data, self.view.root(), &record.path)
            })
            .filter(|record| admits_member(self.denied.as_deref(), &record.path))
            .map(|record: &PathRecord| {
                (
                    record.path.as_slice(),
                    record.stat.size,
                    modified_at(record.stat.mtime_ns),
                )
            });
        let changed = self.changed.iter().filter_map(|(path, now)| match now {
            OnDisk::File(size, modified) => Some((path.as_slice(), *size, *modified)),
            OnDisk::Stale => Some((path.as_slice(), 0, UNIX_EPOCH)),
            OnDisk::Absent => None,
        });
        // As in `entry`, for callers that build no search snapshot.
        let fence = crate::data_layer::read_fence::ReadCheck::current();
        published.chain(changed).filter(move |(path, _, _)| {
            absolute(self.view.root(), path).is_none_or(|path| !fence.refuses(&path))
        })
    }
}

pub(crate) fn is_document_path(path: &[u8]) -> bool {
    document_format(path, true).is_some()
}

fn document_format(path: &[u8], scans: bool) -> Option<aft_documents::Format> {
    let basename = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let dot = basename
        .iter()
        .rposition(|byte| *byte == b'.')
        .filter(|dot| *dot > 0)?;
    std::str::from_utf8(&basename[dot + 1..])
        .ok()
        .and_then(|extension| aft_documents::Format::candidate_extension(extension, scans))
}

fn admits_data_path(close: bool, root: &Path, path: &[u8]) -> bool {
    !close
        || absolute(root, path)
            .is_some_and(|path| !crate::project_content::is_cortexkit_data_outside_carveouts(&path))
}

fn admits_member(denied: Option<&DeniedMembers>, path: &[u8]) -> bool {
    denied.is_none_or(|denied| !denied.holds(path))
}

/// A request's closed names, never a modification of the index's membership.
#[doc(hidden)]
pub struct DeniedMembers {
    sandbox: Arc<DeniedBelow>,
    rules: std::collections::BTreeSet<Vec<u8>>,
}

impl DeniedMembers {
    pub fn holds(&self, path: &[u8]) -> bool {
        self.sandbox.entry_of_member(path).is_some() || self.rules.contains(path)
    }

    pub fn fingerprint(&self) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        for (_, member) in self.sandbox.members() {
            hasher.update(member.as_bytes());
            hasher.update(b"\0");
        }
        if !self.rules.is_empty() {
            hasher.update(b"|rules|");
            for path in &self.rules {
                hasher.update(path);
                hasher.update(b"\0");
            }
        }
        hasher.finalize()
    }
}

/// What the call on this thread must leave out of `view`'s files under
/// `sandbox.read_deny`, or `None` when that names nothing in the checkout.
/// Each denied path in scope that the checkout holds files for is counted for
/// the reply, whatever the call looks for: the count must not tell whether a
/// denied file has a match.
#[doc(hidden)]
pub fn denied_below(
    view: &CheckoutView,
    in_scope: impl Fn(&[u8]) -> bool,
) -> Option<Arc<DeniedMembers>> {
    let deny = read_deny::current()?;
    let denied = deny.below(view.root());
    if denied.is_empty() && deny.rule_filter().is_none() {
        return None;
    }
    let state = view.current_state();
    for (entry, member) in denied.members() {
        let member = member.as_bytes();
        if in_scope(member)
            && (state.position(member).is_some() || !state.directory(member).is_empty())
        {
            deny.note(entry);
        }
    }
    // Count names independently of the query. A note that changed with the
    // pattern would reveal that the hidden file might have contained a match.
    let rules = if deny.rule_filter().is_some() {
        state
            .paths()
            .iter()
            .filter(|record| record.kind != PathKind::Symlink && in_scope(&record.path))
            .filter(|record| denied.entry_of_member(&record.path).is_none())
            .filter(|record| deny.leaves_out_rule_member(view.root(), &record.path))
            .map(|record| record.path.as_slice().to_vec())
            .collect::<std::collections::BTreeSet<_>>()
    } else {
        Default::default()
    };
    (!denied.is_empty() || !rules.is_empty()).then(|| {
        Arc::new(DeniedMembers {
            sandbox: denied,
            rules,
        })
    })
}

/// Whether checkout path `path` is `scope` itself or inside it.
fn in_scope(scope: &[u8], path: &[u8]) -> bool {
    scope.is_empty()
        || path == scope
        || (path.len() > scope.len() && path.starts_with(scope) && path[scope.len()] == b'/')
}

/// `search_root` as a `/`-separated path of the checkout at `root`, or
/// `None` when it is outside it. The root is compared in its canonical
/// form, as today's index compares a search root with its files.
fn checkout_path(root: &Path, search_root: &Path) -> Option<Vec<u8>> {
    let normalize = crate::path_identity::normalize_path;
    let root = normalize(root);
    let canonical = crate::bounded_io::canonicalize(search_root)
        .map(|path| normalize(&path))
        .ok();
    let relative = canonical
        .as_deref()
        .and_then(|path| path.strip_prefix(&root).ok())
        .map(Path::to_path_buf)
        .or_else(|| {
            normalize(search_root)
                .strip_prefix(&root)
                .ok()
                .map(Path::to_path_buf)
        })?;
    let mut path = Vec::new();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        if !path.is_empty() {
            path.push(b'/');
        }
        #[cfg(unix)]
        path.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(part));
        #[cfg(not(unix))]
        path.extend_from_slice(part.to_str()?.as_bytes());
    }
    Some(path)
}

/// The absolute path of checkout path `path` under `root`, spelled with the
/// platform's separators as a filesystem walk spells it.
fn absolute(root: &Path, path: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(root.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path)))
    }
    #[cfg(not(unix))]
    {
        let mut absolute = root.to_path_buf();
        for part in std::str::from_utf8(path).ok()?.split('/') {
            absolute.push(part);
        }
        Some(absolute)
    }
}

/// A recorded modification time, in nanoseconds from the Unix epoch.
fn modified_at(mtime_ns: i64) -> SystemTime {
    let offset = Duration::from_nanos(mtime_ns.unsigned_abs());
    if mtime_ns >= 0 {
        UNIX_EPOCH.checked_add(offset)
    } else {
        UNIX_EPOCH.checked_sub(offset)
    }
    .unwrap_or(UNIX_EPOCH)
}

/// What tests use to run grep and glob the way they ran before the data
/// layer, in a process that runs it, and to see whether a call read it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_hooks {
    use std::cell::Cell;

    thread_local! {
        static TODAY_ONLY: Cell<bool> = const { Cell::new(false) };
        static ANSWERS: Cell<usize> = const { Cell::new(0) };
        static PLANS: Cell<usize> = const { Cell::new(0) };
    }

    #[doc(hidden)]
    pub fn today_only() -> bool {
        TODAY_ONLY.with(Cell::get)
    }

    /// How many candidate queries this thread planned since the last call.
    #[doc(hidden)]
    pub fn take_plans() -> usize {
        PLANS.with(|plans| plans.replace(0))
    }

    pub(super) fn note_plan() {
        PLANS.with(|plans| plans.set(plans.get() + 1));
    }

    pub(super) fn note_answer() {
        ANSWERS.with(|answers| answers.set(answers.get() + 1));
    }
}
