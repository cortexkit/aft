//! Which project roots may build or refresh a semantic index.
//!
//! Embedding a repository is the most expensive thing AFT does: a large
//! checkout costs many hours of local embedding load. AFT therefore builds and
//! refreshes semantic indexes only for repositories a person actually works
//! in. Every other root keeps exact-text (trigram) and identifier search, and
//! may still read a semantic index someone already saved on disk, but never
//! starts or refreshes one.
//!
//! A root is *opened* when one of these holds:
//!
//! 1. A route whose daemon scope stamp is `Head` (a main agent's session), or
//!    an unscoped standalone OpenCode or Pi session, has the root bound right
//!    now.
//! 2. The root belongs to the same Git repository (the same Git common
//!    directory) as a root an interactive session has bound: a delegated
//!    worker's linked worktree of a repository the user has open.
//! 3. The root lies inside a user-tier `index.roots` entry that selects the
//!    `semantic` index (a standing root the user asked AFT to keep indexed).
//!
//! Everything else is not opened: helper routes such as sidekick or reader
//! runs and the runner preflight (harness `runner`), MCP binds, federated
//! binds, and a cross-project `aft_search` with `path`.
//!
//! [`admission`] is the single predicate every semantic start, refresh and
//! notice consults. The registry it reads is process-wide because a worker
//! worktree's answer depends on what other roots (other actors) have open.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use parking_lot::Mutex;
use subc_protocol::scope::ScopeKind;

use crate::config::{IndexKind, IndexRootConfig};
use crate::data_layer::status::MeaningOff;
use crate::harness::Harness;

/// Text stored as the semantic status of a root that is not opened and has no
/// saved semantic index to read. Surfaces recognise it with
/// [`is_not_opened_status`] and report `off (not opened)`.
pub const NOT_OPENED_STATUS: &str =
    "semantic indexing is off: this project is not open in any interactive session";

/// The label status surfaces show for a root that is not opened.
pub const NOT_OPENED_LABEL: &str = "off (not opened)";

/// Why a root may build a semantic index, or that it may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticAdmission {
    /// An interactive session has this root bound.
    InteractiveSession,
    /// This root is a checkout of a repository an interactive session has open.
    OpenedRepository,
    /// A user-tier `index.roots` entry selecting `semantic` covers this root.
    StandingRoot,
    /// None of the above: read a saved index if one exists, never build one.
    NotOpened,
}

impl SemanticAdmission {
    pub fn admits(self) -> bool {
        self != Self::NotOpened
    }
}

/// Only a head stamp opens a scoped route's root. Without a daemon stamp,
/// only the standalone OpenCode and Pi plugin paths open their roots.
pub fn opens_root(harness: Option<&Harness>, scope: Option<ScopeKind>) -> bool {
    match scope {
        Some(kind) => kind == ScopeKind::Head,
        None => matches!(harness, Some(Harness::Opencode | Harness::Pi)),
    }
}

thread_local! {
    // The outer option distinguishes a standalone configure from an unscoped daemon bind.
    static DAEMON_BIND_SCOPE: std::cell::Cell<Option<Option<ScopeKind>>> = const { std::cell::Cell::new(None) };
}

#[doc(hidden)]
pub fn daemon_bind_scope() -> Option<Option<ScopeKind>> {
    DAEMON_BIND_SCOPE.get()
}

/// Passes the daemon's scope to configure out of band, never through request arguments.
#[doc(hidden)]
pub fn with_daemon_bind_scope<T>(scope: Option<ScopeKind>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Option<ScopeKind>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DAEMON_BIND_SCOPE.set(self.0);
        }
    }
    let _restore = Restore(DAEMON_BIND_SCOPE.replace(Some(scope)));
    run()
}

#[derive(Debug, Clone)]
struct OpenedRoot {
    root: PathBuf,
    repository: Option<PathBuf>,
}

#[derive(Default)]
struct Registry {
    /// Keyed by (session, canonical root): one interactive session may bind
    /// several roots, and several sessions may bind one root.
    opened: HashMap<(String, PathBuf), OpenedRoot>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Lets a bound checkout recheck admission after an opener changes, without
/// looking up Git identity on every query.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Per-session record of the roots whose "semantic search is off" notice the
/// session has already been shown, so it is shown once per session and root.
static NOTICES_SHOWN: LazyLock<Mutex<HashSet<(String, PathBuf)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// The reason each session was last told for search by meaning being off on
/// this computer. A session is told again only when the reason changes.
static MEANING_OFF_SHOWN: LazyLock<Mutex<HashMap<String, MeaningOff>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn canonical(root: &Path) -> PathBuf {
    crate::path_identity::ProjectRootId::from_path(root)
        .map(crate::path_identity::ProjectRootId::into_path_buf)
        .unwrap_or_else(|_| root.to_path_buf())
}

/// Record that interactive `session` has `root` bound.
pub fn note_opened(session: &str, root: &Path) {
    let root = canonical(root);
    let repository = repository_identity(&root);
    let mut registry = REGISTRY.lock();
    let key = (session.to_string(), root.clone());
    if registry
        .opened
        .get(&key)
        .is_none_or(|previous| previous.repository != repository)
    {
        registry.opened.insert(key, OpenedRoot { root, repository });
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Record that `session` no longer has `root` bound. A root another session
/// still has open stays opened.
pub fn note_closed(session: &str, root: &Path) {
    let root = canonical(root);
    let mut registry = REGISTRY.lock();
    if registry
        .opened
        .remove(&(session.to_string(), root))
        .is_some()
    {
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// The one predicate deciding whether `root` may build or refresh a semantic
/// index. `standing_roots` is the user-tier `index.roots` list from the
/// resolved configuration.
pub fn admission(root: &Path, standing_roots: &[IndexRootConfig]) -> SemanticAdmission {
    admission_with_repository_identity(
        &REGISTRY,
        &canonical(root),
        standing_roots,
        repository_identity,
    )
}

fn admission_with_repository_identity(
    roots: &Mutex<Registry>,
    root: &Path,
    standing_roots: &[IndexRootConfig],
    resolve_repository: impl FnOnce(&Path) -> Option<PathBuf>,
) -> SemanticAdmission {
    let needs_repository = {
        let registry = roots.lock();
        if registry.opened.values().any(|opened| opened.root == root) {
            return SemanticAdmission::InteractiveSession;
        }
        !registry.opened.is_empty()
    };
    // Git identity discovery can read and canonicalize several filesystem
    // paths. Other sessions must be able to bind or close roots while it runs.
    let repository = needs_repository.then(|| resolve_repository(root)).flatten();
    {
        let registry = roots.lock();
        if registry.opened.values().any(|opened| opened.root == root) {
            return SemanticAdmission::InteractiveSession;
        }
        if let Some(repository) = repository {
            if registry
                .opened
                .values()
                .any(|opened| opened.repository.as_ref() == Some(&repository))
            {
                return SemanticAdmission::OpenedRepository;
            }
        }
    }
    if standing_root_covers(root, standing_roots) {
        return SemanticAdmission::StandingRoot;
    }
    SemanticAdmission::NotOpened
}

fn standing_root_covers(root: &Path, standing_roots: &[IndexRootConfig]) -> bool {
    if standing_roots.is_empty() {
        return false;
    }
    let home = crate::environment::non_empty_os_var("HOME")
        .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from);
    standing_roots
        .iter()
        .filter(|entry| entry.indexes.contains(&IndexKind::Semantic))
        .filter_map(|entry| {
            crate::config::expand_index_root_path(&entry.path, home.as_deref()).ok()
        })
        .any(|path| root.starts_with(canonical(&path)))
}

/// The admission of one root, re-evaluated each time a long-lived semantic
/// worker is about to embed, so a root that stops being opened stops
/// refreshing without its worker being torn down.
#[derive(Debug, Clone)]
pub struct LiveAdmission {
    /// `None` admits unconditionally: a worker a test drives directly.
    subject: Option<(PathBuf, std::sync::Arc<Vec<IndexRootConfig>>)>,
}

impl LiveAdmission {
    pub fn for_root(root: &Path, standing_roots: &[IndexRootConfig]) -> Self {
        Self {
            subject: Some((
                root.to_path_buf(),
                std::sync::Arc::new(standing_roots.to_vec()),
            )),
        }
    }

    #[cfg(test)]
    pub fn always() -> Self {
        Self { subject: None }
    }

    pub fn admits(&self) -> bool {
        match &self.subject {
            Some((root, standing_roots)) => admission(root, standing_roots).admits(),
            None => true,
        }
    }
}

/// The Git common directory of the repository containing `root`, read from
/// the `.git` marker without running git. A linked worktree's `.git` file
/// names its private Git directory, whose `commondir` file names the shared
/// one; a main checkout's `.git` directory is the common directory itself.
/// `None` for a root outside any Git repository.
fn repository_identity(root: &Path) -> Option<PathBuf> {
    let mut dir = Some(root);
    while let Some(current) = dir {
        let marker = current.join(".git");
        if let Ok(metadata) = std::fs::metadata(&marker) {
            let git_dir = if metadata.is_dir() {
                marker
            } else {
                aft_base::cloud_files::require_local_metadata(&marker, &metadata).ok()?;
                let pointer = std::fs::read_to_string(&marker).ok()?;
                let pointer = pointer.trim().strip_prefix("gitdir:")?.trim();
                let pointer = PathBuf::from(pointer);
                if pointer.is_absolute() {
                    pointer
                } else {
                    current.join(pointer)
                }
            };
            let common = match crate::bounded_io::read_content_to_string(git_dir.join("commondir"))
            {
                Ok(text) => {
                    let text = PathBuf::from(text.trim());
                    if text.is_absolute() {
                        text
                    } else {
                        git_dir.join(text)
                    }
                }
                Err(_) => git_dir,
            };
            return Some(std::fs::canonicalize(&common).unwrap_or(common));
        }
        dir = current.parent();
    }
    None
}

/// Whether a semantic status message is the not-opened marker.
pub fn is_not_opened_status(message: &str) -> bool {
    message == NOT_OPENED_STATUS
}

/// The one-line notice an `aft_search` reply carries the first time `session`
/// searches `root` while semantic search is off for it, or `None` when the
/// session has already been told.
pub fn take_notice(session: &str, root: &Path) -> Option<String> {
    let root = canonical(root);
    if !NOTICES_SHOWN
        .lock()
        .insert((session.to_string(), root.clone()))
    {
        return None;
    }
    Some("This repository is not open for meaning search. Use exact search, or ask the person to include the repository in indexing.".into())
}

/// The line a search reply shows the first time `session` meets this reason
/// for search by meaning being off. The reason belongs to the computer, so
/// searching another root does not show it again.
pub fn take_meaning_off_notice(session: &str, off: MeaningOff) -> Option<&'static str> {
    (MEANING_OFF_SHOWN.lock().insert(session.to_string(), off) != Some(off))
        .then(|| off.search_line())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit10_repository_resolution_does_not_hold_registry() {
        let opened = tempfile::tempdir().unwrap();
        let subject = tempfile::tempdir().unwrap();
        let roots = Mutex::new(Registry::default());
        let root = canonical(opened.path());
        roots.lock().opened.insert(
            ("test".to_string(), root.clone()),
            OpenedRoot {
                root,
                repository: None,
            },
        );
        let result =
            admission_with_repository_identity(&roots, &canonical(subject.path()), &[], |_| {
                assert!(
                    roots.try_lock().is_some(),
                    "repository I/O held the registry lock"
                );
                None
            });
        assert_eq!(result, SemanticAdmission::NotOpened);
    }

    fn git_repo(path: &Path) {
        std::fs::create_dir_all(path.join(".git")).unwrap();
    }

    fn linked_worktree(main: &Path, worktree: &Path, name: &str) {
        let private = main.join(".git").join("worktrees").join(name);
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
    }

    #[test]
    fn only_interactive_harnesses_open_roots() {
        let standalone_opens = |label: &str| opens_root(label.parse().ok().as_ref(), None);
        assert!(standalone_opens("opencode"));
        assert!(standalone_opens("pi"));
        assert!(!standalone_opens("runner"));
        assert!(!standalone_opens("mcp:claude-code"));
        assert!(!standalone_opens("aft-gh-shim"));
        assert!(!standalone_opens(&format!("fed:{}", "a".repeat(32))));
    }

    #[test]
    fn a_root_is_opened_only_while_an_interactive_session_binds_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        git_repo(&root);
        assert_eq!(admission(&root, &[]), SemanticAdmission::NotOpened);
        note_opened("ses-open", &root);
        assert_eq!(admission(&root, &[]), SemanticAdmission::InteractiveSession);
        note_closed("ses-open", &root);
        assert_eq!(admission(&root, &[]), SemanticAdmission::NotOpened);
    }

    #[test]
    fn a_linked_worktree_of_an_opened_repository_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        git_repo(&main);
        let worktree = dir.path().join("worktree");
        linked_worktree(&main, &worktree, "task");
        let unrelated = dir.path().join("unrelated");
        git_repo(&unrelated);

        assert_eq!(admission(&worktree, &[]), SemanticAdmission::NotOpened);
        note_opened("ses-main", &main);
        assert_eq!(
            admission(&worktree, &[]),
            SemanticAdmission::OpenedRepository
        );
        assert_eq!(admission(&unrelated, &[]), SemanticAdmission::NotOpened);
        note_closed("ses-main", &main);
        assert_eq!(admission(&worktree, &[]), SemanticAdmission::NotOpened);
    }

    #[test]
    fn a_standing_root_selecting_semantic_admits_roots_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("clones").join("project");
        git_repo(&root);
        let entry = |indexes: Vec<IndexKind>| IndexRootConfig {
            path: dir.path().join("clones").display().to_string(),
            indexes,
        };
        assert_eq!(
            admission(&root, &[entry(vec![IndexKind::Search])]),
            SemanticAdmission::NotOpened
        );
        assert_eq!(
            admission(
                &root,
                &[entry(vec![IndexKind::Search, IndexKind::Semantic])]
            ),
            SemanticAdmission::StandingRoot
        );
    }

    #[test]
    fn the_notice_is_taken_once_per_session_and_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("openclaw");
        git_repo(&root);
        let first = take_notice("ses-notice", &root).expect("first search is told");
        assert_eq!(first, "This repository is not open for meaning search. Use exact search, or ask the person to include the repository in indexing.");
        assert_eq!(take_notice("ses-notice", &root), None);
        assert!(take_notice("ses-other", &root).is_some());
    }

    #[test]
    fn the_meaning_off_line_is_shown_once_per_session_and_again_for_a_new_reason() {
        let take = |session| move |off| take_meaning_off_notice(session, off);
        let (first, other) = (take("ses-off-first"), take("ses-off-other"));
        assert_eq!(first(MeaningOff::EngineNotInstalled), Some("Search by meaning is off, because the Local AI Engine isn't installed. These results come from text and names. The person can add it with `ck setup synapse`, if this computer has a graphics card that it can use."));
        assert_eq!(first(MeaningOff::EngineNotInstalled), None);
        assert_eq!(first(MeaningOff::NoModel), Some("Search by meaning is off, because this computer has no model for it yet. These results come from text and names. The person can turn it on with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB)."));
        assert_eq!(first(MeaningOff::NoModel), None);
        assert_eq!(other(MeaningOff::UnusableGraphics), Some("Search by meaning is off, because the Local AI Engine can't use this computer's graphics. These results come from text and names."));
    }
}
