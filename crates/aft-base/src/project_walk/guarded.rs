use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::{DirEntry, WalkBuilder};

use crate::bounded_io::walk_thread::WalkThreadContext;
use crate::guarded_search::Folder;

/// A broad walk can be made from repeated passes. Use the same rule for
/// their filters and for any extra directory probes outside the walker.
#[derive(Clone, Default)]
pub struct WalkGuard {
    root: PathBuf,
    physical: PathBuf,
    folders: Arc<[Folder]>,
}

impl WalkGuard {
    pub fn for_root(root: &Path) -> Self {
        #[cfg(target_os = "macos")]
        if let Some(home) = crate::guarded_search::home() {
            let physical = crate::path_resolution::resolve(root, false);
            if let Some(physical) = physical {
                let mut guard = Self::at_home(&home, &physical);
                guard.root = root.to_path_buf();
                if guard.is_active() {
                    let mut starts = vec![physical];
                    starts.extend(
                        crate::bounded_io::named_search_starts()
                            .into_iter()
                            .filter_map(|path| crate::path_resolution::resolve(&path, false)),
                    );
                    let folders = crate::guarded_search::omitted(&home, &starts);
                    guard.folders = guard
                        .folders
                        .iter()
                        .filter(|folder| folders.contains(folder))
                        .cloned()
                        .collect();
                }
                return guard;
            }
        }
        let _ = root;
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        !self.folders.is_empty()
    }

    #[cfg(any(target_os = "macos", all(test, unix)))]
    fn at_home(home: &Path, root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            physical: root.to_path_buf(),
            folders: crate::guarded_search::omitted(home, &[root.to_path_buf()]).into(),
        }
    }

    /// Ask before probing a candidate. Rebase through the walker root's
    /// spelling if following its links changed the location.
    pub fn prunes(&self, path: &Path) -> bool {
        if self.folders.is_empty() {
            return false;
        }
        let rebased = (self.root != self.physical)
            .then(|| {
                path.strip_prefix(&self.root)
                    .ok()
                    .map(|tail| self.physical.join(tail))
            })
            .flatten();
        let actual = rebased.as_deref().unwrap_or(path);
        #[cfg(target_os = "macos")]
        let actual = actual
            .strip_prefix("/System/Volumes/Data")
            .ok()
            .or_else(|| actual.strip_prefix("/.nofollow").ok())
            .map(|tail| Path::new("/").join(tail));
        #[cfg(target_os = "macos")]
        let actual = actual
            .as_ref()
            .map(PathBuf::as_path)
            .unwrap_or(rebased.as_deref().unwrap_or(path));
        let Some(folder) = self.folders.iter().find(|folder| folder.contains(actual)) else {
            return false;
        };
        let shown = folder
            .path
            .strip_prefix(&self.physical)
            .ok()
            .map(|tail| self.root.join(tail));
        crate::bounded_io::note_guarded_walk_skip(
            &self.root,
            shown.as_deref().unwrap_or(&folder.path),
        );
        true
    }
}

/// The serial `ignore` iterator opens a directory before `filter_entry` can
/// see it. Its parallel walker checks the filter before enqueuing the entry
/// for a read. Use one worker and backpressure, only for guarded walks.
pub struct GuardedWalkBuilder {
    builder: WalkBuilder,
    guard: WalkGuard,
}

impl GuardedWalkBuilder {
    pub fn new(root: &Path) -> Self {
        Self::with_guard(root, WalkGuard::for_root(root))
    }

    pub fn for_roots(roots: &[PathBuf]) -> Self {
        let mut guard = WalkGuard::for_root(&roots[0]);
        #[cfg(target_os = "macos")]
        if roots.len() > 1 {
            if let Some(home) = crate::guarded_search::home() {
                // Multi-root callers canonicalize each root before adding it.
                guard.folders = crate::guarded_search::omitted(&home, roots).into();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = &mut guard;
        let mut builder = Self::with_guard(&roots[0], guard);
        for root in &roots[1..] {
            builder.builder.add(root);
        }
        builder
    }

    fn with_guard(root: &Path, guard: WalkGuard) -> Self {
        let mut builder = Self {
            builder: WalkBuilder::new(root),
            guard,
        };
        if !builder.guard.folders.is_empty() {
            builder.builder.threads(1);
            builder.filter_entry(|_| true);
        }
        builder
    }

    pub fn filter_entry(
        &mut self,
        keep: impl Fn(&DirEntry) -> bool + Send + Sync + 'static,
    ) -> &mut Self {
        let guard = self.guard.clone();
        if guard.folders.is_empty() {
            self.builder.filter_entry(keep);
        } else {
            self.builder
                .filter_entry(move |entry| !guard.prunes(entry.path()) && keep(entry));
        }
        self
    }

    pub fn build(&self) -> WalkEntries {
        if self.guard.folders.is_empty() {
            return WalkEntries::Serial(self.builder.build());
        }
        let context = match crate::bounded_io::walk_thread::capture(&self.guard.root) {
            Ok(context) => context,
            Err(error) => return WalkEntries::Error(Some(error)),
        };
        let walker = self.builder.build_parallel();
        let (send, receive) = std::sync::mpsc::sync_channel(0);
        let worker = std::thread::Builder::new()
            .name("aft-guarded-walk".into())
            .spawn(move || {
                // `ignore` also constructs a visitor to report errors when
                // preparing roots. Install the context when a worker first
                // receives an entry, not when the visitor is constructed.
                let context = Arc::new(std::sync::Mutex::new(Some(context)));
                walker.run(|| {
                    let context = Arc::clone(&context);
                    let mut first_entry = true;
                    let mut scope = None;
                    let send = send.clone();
                    Box::new(move |entry| {
                        if entry.is_ok() && std::mem::take(&mut first_entry) {
                            let context = context.lock().unwrap_or_else(|e| e.into_inner()).take();
                            if let Some(context) = context {
                                match context.enter() {
                                    Ok(entered) => scope = Some(entered),
                                    Err(error) => {
                                        let _ = send.send(Err(ignore::Error::Io(error)));
                                        return ignore::WalkState::Quit;
                                    }
                                }
                            }
                        }
                        let _keep_scope = &scope;
                        if !crate::bounded_io::walk_thread::active() || send.send(entry).is_err() {
                            ignore::WalkState::Quit
                        } else {
                            ignore::WalkState::Continue
                        }
                    })
                });
            });
        match worker {
            Ok(worker) => WalkEntries::Parallel(ParallelEntries {
                receive: Some(receive),
                worker: Some(worker),
            }),
            Err(error) => WalkEntries::Error(Some(error)),
        }
    }
}

impl AsMut<WalkBuilder> for GuardedWalkBuilder {
    fn as_mut(&mut self) -> &mut WalkBuilder {
        &mut self.builder
    }
}

pub enum WalkEntries {
    Serial(ignore::Walk),
    Parallel(ParallelEntries),
    Error(Option<std::io::Error>),
}

impl Iterator for WalkEntries {
    type Item = Result<DirEntry, ignore::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Serial(walk) => walk.next(),
            Self::Parallel(walk) => walk.receive.as_ref()?.recv().ok(),
            Self::Error(error) => error.take().map(|error| Err(ignore::Error::Io(error))),
        }
    }
}

pub struct ParallelEntries {
    receive: Option<std::sync::mpsc::Receiver<Result<DirEntry, ignore::Error>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ParallelEntries {
    fn drop(&mut self) {
        // Wake a worker waiting to hand the consumer its next entry.
        self.receive.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn guarded_search_filters_before_ignore_opens_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let documents = home.join("Documents");
        fs::create_dir(&documents).unwrap();
        fs::write(documents.join("private.txt"), "not searched").unwrap();
        fs::write(home.join("public.txt"), "searched").unwrap();
        fs::set_permissions(&documents, fs::Permissions::from_mode(0o000)).unwrap();
        let control_read = fs::read_dir(&documents);
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                control_read.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }

        let budget = crate::bounded_io::Budget::after(std::time::Duration::from_secs(5));
        let (paths, response) = crate::bounded_io::with_budget(Some(budget), || {
            let builder = GuardedWalkBuilder::with_guard(&home, WalkGuard::at_home(&home, &home));
            let result: Result<Vec<_>, _> = builder
                .build()
                .map(|entry| entry.map(DirEntry::into_path))
                .collect();
            let response = crate::bounded_io::finish_response(crate::protocol::Response::success(
                "guarded-walk",
                serde_json::json!({"text": "public.txt"}),
            ));
            (result, response)
        });
        fs::set_permissions(&documents, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = paths.expect("the walker never tried opening the unreadable folder");
        assert!(paths.contains(&home.join("public.txt")));
        assert!(!paths.iter().any(|path| path.starts_with(&documents)));
        assert_eq!(response.data["complete"], false);
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("Documents"));

        let builder =
            GuardedWalkBuilder::with_guard(&documents, WalkGuard::at_home(&home, &documents));
        assert!(builder
            .build()
            .any(|entry| entry.unwrap().path() == documents.join("private.txt")));
    }

    #[test]
    fn guarded_search_omissions_reach_disclosure_only_search() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let downloads = home.join("Downloads");
        let response = crate::bounded_io::with_skip_disclosure(|| {
            assert!(WalkGuard::at_home(&home, &home).prunes(&downloads));
            crate::protocol::Response::success(
                "guarded-search",
                serde_json::json!({"text": "No matches"}),
            )
        });
        assert_eq!(response.data["complete"], false);
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("Downloads"));
    }
}
