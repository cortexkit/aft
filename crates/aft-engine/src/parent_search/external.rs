use std::path::{Path, PathBuf};

/// A repository outside the configured root that `aft_search` was given as
/// its `path`, answered from the repository's own checkout in the data
/// layer once `aft index` or another AFT has published one. A context can
/// reuse it from its cache of recently searched checkouts.
#[doc(hidden)]
pub struct ExternalSearch {
    pub(crate) checkout: std::sync::Arc<crate::data_layer::runtime::DataCheckout>,
    /// A search context for the repository alone, answering from
    /// `checkout` (see `AppContext::pin_data_checkout`).
    pub(crate) engine: crate::context::AppContext,
    /// Set until the first search: the bind has just compared the files on
    /// disk with the publication, so that search need not again.
    pub(crate) just_bound: std::sync::atomic::AtomicBool,
    watched: bool,
    query_lock: parking_lot::Mutex<()>,
    dispatch: SearchDispatch,
}

/// How long a repository whose store could not be bound is answered by the
/// folder scan before its store is tried again.
const BIND_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

fn failed_binds(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, std::time::Instant>> {
    static FAILED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    FAILED.get_or_init(Default::default)
}

fn recently_failed(root: &Path) -> bool {
    failed_binds()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .is_some_and(|at| at.elapsed() < BIND_RETRY_AFTER)
}

fn note_failure(root: &Path) {
    failed_binds()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(root.to_path_buf(), std::time::Instant::now());
}

impl ExternalSearch {
    /// The search of the repository at `root` for `ctx`, bound now if `ctx`
    /// holds none: `None` when the command dispatcher or published checkout
    /// is missing. The caller falls through to the bounded search instead.
    #[doc(hidden)]
    pub fn of(ctx: &crate::context::AppContext, root: &Path) -> Option<std::sync::Arc<Self>> {
        let dispatch = SEARCH.get().copied()?;
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        ctx.external_data_search(&root, || Self::bind(ctx, &root, dispatch))
    }

    /// A route-held checkout already has its own lifecycle and watcher. Query
    /// its published planes without opening or refreshing another checkout.
    #[doc(hidden)]
    pub fn from_held(
        ctx: &crate::context::AppContext,
        reader: &crate::context::AppContext,
        root: &Path,
    ) -> Option<(
        std::sync::Arc<Self>,
        crate::data_layer::checkout::CheckoutView,
    )> {
        let dispatch = SEARCH.get().copied()?;
        let checkout = reader.project_folder_checkout()?;
        let view = checkout.view()?;
        let config = reader.config();
        let search = ctx.cached_external_search(
            root,
            true,
            |search| {
                let cached = search.engine.config();
                std::sync::Arc::ptr_eq(&search.checkout, &checkout)
                    && cached.semantic == config.semantic
                    && cached.indexes.trigram == config.indexes.trigram
                    && cached.indexes.semantic == config.indexes.semantic
            },
            || {
                Some(Self::query_engine(
                    ctx,
                    root,
                    checkout.clone(),
                    dispatch,
                    Some(&config),
                ))
            },
        )?;
        Some((search, view))
    }

    /// Compare a published checkout with disk before the caller checks who
    /// can read its members. Dispatch must not rescan after that check.
    /// `None` when they could not be compared: nothing watches the checkout,
    /// so its view may miss any change and the caller reads the files instead.
    #[doc(hidden)]
    pub fn view_for_read_check(&self) -> Option<crate::data_layer::checkout::CheckoutView> {
        if !self.watched
            && !self
                .just_bound
                .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            if let Err(error) = self.checkout.checkout().rescan() {
                crate::slog_warn!(
                    "data layer could not compare {} with its files: {error}",
                    self.checkout.root().display()
                );
                return None;
            }
        }
        self.checkout.view()
    }

    #[doc(hidden)]
    pub fn reader_context(&self) -> &crate::context::AppContext {
        &self.engine
    }

    /// Do not return an index answer if the checkout gained a new, unchecked
    /// member while the search was running.
    #[doc(hidden)]
    pub fn same_text_view(&self, checked: &crate::data_layer::checkout::CheckoutView) -> bool {
        self.checkout.view().is_some_and(|view| {
            !view.rescanning() && view.text_generation() == checked.text_generation()
        })
    }

    fn bind(
        ctx: &crate::context::AppContext,
        root: &Path,
        dispatch: SearchDispatch,
    ) -> Option<Self> {
        let storage = ctx.storage_dir();
        let planes = crate::data_layer::checkout::Planes {
            text: true,
            callgraph: false,
        };
        // A checkout with no publication would start a build as it binds,
        // and a repository with no store would get one, so a query of
        // another repository looks first, with a foreground bind that
        // starts nothing.
        if !crate::data_layer::runtime::has_family_store(root, &storage) {
            return None;
        }
        let published = crate::data_layer::runtime::bind_foreground(root, &storage, planes)
            .ok()?
            .view()
            .is_some();
        if !published {
            return None;
        }
        // A store that cannot be bound is not retried on every query: each
        // try reads the publication again, and an agent's searches of one
        // other repository can come many times a minute.
        if recently_failed(root) {
            return None;
        }
        let checkout =
            crate::data_layer::runtime::DataCheckout::open_planes(root, &storage, None, planes)
                .map_err(|error| {
                    crate::slog_warn!("data layer could not bind {}: {error}", root.display());
                    note_failure(root);
                })
                .ok()?;
        Some(Self::query_engine(ctx, root, checkout, dispatch, None))
    }

    fn query_engine(
        ctx: &crate::context::AppContext,
        root: &Path,
        checkout: std::sync::Arc<crate::data_layer::runtime::DataCheckout>,
        dispatch: SearchDispatch,
        held_config: Option<&crate::config::Config>,
    ) -> Self {
        let session = ctx.config();
        let effective = held_config.unwrap_or(&session);
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.to_path_buf());
        config.storage_dir = Some(ctx.storage_dir());
        // The engine reads only the pinned checkout, never a view of its own.
        config.indexes.trigram = held_config.is_none() || effective.indexes.trigram;
        config.indexes.semantic = effective.indexes.semantic;
        config.indexes.callgraph = false;
        config.semantic = effective.semantic.clone();
        let engine = crate::context::AppContext::with_app_and_provider(
            ctx.app(),
            Box::new(crate::parser::TreeSitterProvider::new()),
            config,
        );
        engine.pin_data_checkout(std::sync::Arc::clone(&checkout));
        Self {
            checkout,
            engine,
            just_bound: std::sync::atomic::AtomicBool::new(true),
            watched: held_config.is_some(),
            query_lock: parking_lot::Mutex::new(()),
            dispatch,
        }
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_failed_comparison_of_an_outside_repository_gives_no_view() {
        use crate::data_layer::{checkout::Planes, surfaces::index_root};
        let dirs = tempfile::tempdir().unwrap();
        let storage = dirs.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let ctx = crate::context::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                ..Default::default()
            },
        );
        let root = dirs.path().canonicalize().unwrap().join("external");
        std::fs::create_dir(&root).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("lib.rs"), "pub fn old_code() {}\n").unwrap();
        index_root(
            &root,
            &storage,
            Planes {
                text: true,
                callgraph: false,
            },
        )
        .unwrap();
        let search = ExternalSearch::bind(&ctx, &root, |_, _| unreachable!()).unwrap();
        assert!(search.view_for_read_check().is_some());
        std::fs::write(root.join("new.rs"), "pub fn added() {}\n").unwrap();
        let moved = root.with_file_name("moved");
        std::fs::rename(&root, &moved).unwrap();
        assert!(search.checkout.checkout().rescan().is_err());
        assert!(
            search.view_for_read_check().is_none(),
            "a view that could not be compared must not answer"
        );
        std::fs::rename(&moved, &root).unwrap();
        let view = search.view_for_read_check().unwrap();
        assert!(view.current_state().get(b"new.rs").is_some());
    }

    #[test]
    fn memory_retention_external_search_evicts_lru_but_keeps_in_flight_arc() {
        use crate::data_layer::{checkout::Planes, surfaces::index_root};

        let dirs = tempfile::tempdir().unwrap();
        let storage = dirs.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let ctx = crate::context::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                ..Default::default()
            },
        );
        let dispatch: SearchDispatch =
            |req, _| crate::protocol::Response::success(&req.id, serde_json::Value::Null);
        let mut roots = Vec::new();
        let bind = |root: &Path| {
            ctx.external_data_search(root, || ExternalSearch::bind(&ctx, root, dispatch))
                .expect("published external search")
        };
        for i in 0..=8 {
            let root = dirs.path().join(format!("external-{i}"));
            std::fs::create_dir(&root).unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success());
            std::fs::write(root.join("lib.rs"), format!("pub fn answer_{i}() {{}}\n")).unwrap();
            let root = root.canonicalize().unwrap();
            index_root(
                &root,
                &storage,
                Planes {
                    text: true,
                    callgraph: false,
                },
            )
            .unwrap();
            roots.push(root);
        }
        let recent = bind(&roots[0]);
        let in_flight = bind(&roots[1]);
        for root in &roots[2..8] {
            bind(root);
        }
        assert!(Arc::ptr_eq(&recent, &bind(&roots[0])));
        bind(&roots[8]);

        assert!(
            ctx.external_data_search(&roots[1], || None).is_none(),
            "cold entry stayed cached"
        );
        assert!(in_flight.checkout.view().is_some());
        assert!(Arc::ptr_eq(
            &recent,
            &ctx.external_data_search(&roots[0], || None).unwrap()
        ));
        let memory = ctx.memory_root_snapshot().data_layer.unwrap();
        assert_eq!(memory.counts["external_checkouts"], 8);
        assert!(memory.counts["external_checkout_bytes"] > 0);
    }

    /// An answer borrowed from another checkout is thrown away when that
    /// checkout's text view is no longer the one whose members were checked.
    /// A third checkout's publication changes no member, so it stays valid;
    /// a new file does not.
    #[test]
    fn a_borrowed_answer_survives_another_checkouts_publication_but_not_a_new_member() {
        use crate::data_layer::{checkout::Planes, surfaces::index_root};

        let dirs = tempfile::tempdir().unwrap();
        let storage = dirs.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=AFT Test",
                    "-c",
                    "user.email=aft@example.test"
                ])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success());
        };
        let searched = dirs.path().join("searched");
        let other = dirs.path().join("other");
        std::fs::create_dir(&searched).unwrap();
        git(&searched, &["init", "--quiet"]);
        std::fs::write(searched.join("lib.rs"), "pub fn answer() {}\n").unwrap();
        git(&searched, &["add", "lib.rs"]);
        git(&searched, &["commit", "--quiet", "-m", "Initial commit"]);
        git(
            &searched,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(other.join("other.rs"), "pub fn other() {}\n").unwrap();
        let planes = Planes {
            text: true,
            callgraph: false,
        };
        let searched = searched.canonicalize().unwrap();
        index_root(&searched, &storage, planes).unwrap();
        let ctx = crate::context::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                ..Default::default()
            },
        );
        let external = ExternalSearch::bind(&ctx, &searched, |req, _| {
            crate::protocol::Response::success(&req.id, serde_json::Value::Null)
        })
        .expect("published external search");
        let checked = external.view_for_read_check().unwrap();

        index_root(&other.canonicalize().unwrap(), &storage, planes).unwrap();
        assert!(external.same_text_view(&checked));

        std::fs::write(searched.join("added.rs"), "pub fn added() {}\n").unwrap();
        external.view_for_read_check().unwrap();
        assert!(!external.same_text_view(&checked));
    }

    #[test]
    fn evicting_a_released_folder_does_not_wait_for_another_bind() {
        use std::sync::mpsc;
        use std::time::Duration;

        let ctx = crate::context::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let timeout = Duration::from_secs(10);
        std::thread::scope(|scope| {
            let (started_tx, started_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let (evicted_tx, evicted_rx) = mpsc::channel();
            scope.spawn(|| {
                ctx.external_data_search(Path::new("/review/other-repository"), move || {
                    if started_tx.send(()).is_ok() {
                        let _ = resume_rx.recv();
                    }
                    None
                })
            });
            started_rx.recv_timeout(timeout).expect("bind started");
            let ctx = &ctx;
            scope.spawn(move || {
                ctx.mark_external_searches_for_eviction();
                let _ = evicted_tx.send(());
            });
            let evicted = evicted_rx.recv_timeout(timeout);
            let (queried_tx, queried_rx) = mpsc::channel();
            scope.spawn(move || {
                ctx.external_data_search(Path::new("/review/released-folder"), || None);
                let _ = queried_tx.send(());
            });
            let queried = queried_rx.recv_timeout(timeout);
            resume_tx.send(()).unwrap();
            evicted.expect("eviction was marked while the other bind was paused");
            queried.expect("another query used the cache while the first bind was paused");
        });
    }
}

type SearchDispatch =
    fn(&crate::protocol::RawRequest, &crate::context::AppContext) -> crate::protocol::Response;

static SEARCH: std::sync::OnceLock<SearchDispatch> = std::sync::OnceLock::new();

#[doc(hidden)]
pub fn register(dispatch: SearchDispatch) {
    let _ = SEARCH.set(dispatch);
}

impl ExternalSearch {
    /// Answers from an external checkout. A held checkout's actor maintains
    /// its own text and meaning indexes. A published-only checkout compares
    /// files on disk and reads the stored vectors without filling them. Both
    /// can borrow the caller's model for compatible queries. Returns the reply
    /// and the number of paths that differ from the publication.
    #[doc(hidden)]
    pub fn search(
        &self,
        req: &crate::protocol::RawRequest,
        ctx: &crate::context::AppContext,
    ) -> (crate::protocol::Response, usize) {
        self.view_for_read_check();
        self.search_checked(req, ctx)
    }

    #[doc(hidden)]
    pub fn search_checked(
        &self,
        req: &crate::protocol::RawRequest,
        ctx: &crate::context::AppContext,
    ) -> (crate::protocol::Response, usize) {
        // A cached engine must not exchange query models with two callers at once.
        let _query = self.query_lock.lock();
        let caller = ctx.config();
        let config = if self.watched {
            self.engine.config()
        } else {
            caller.clone()
        };
        let can_borrow = !self.watched || config.semantic == caller.semantic;
        let cached = self.watched && self.engine.semantic_embedding_model().lock().is_some();
        if self.watched && (!can_borrow || cached) {
            if !cached && config.indexes.semantic {
                *self.engine.semantic_embedding_model().lock() =
                    crate::semantic_index::EmbeddingModel::from_config_for_query(&config.semantic)
                        .ok();
            }
            return self.dispatch_query(req);
        }
        let mut lent = can_borrow
            .then(|| ctx.semantic_embedding_model().lock().take())
            .flatten();
        if config.indexes.semantic {
            if lent.is_none() {
                lent =
                    crate::semantic_index::EmbeddingModel::from_config_for_query(&config.semantic)
                        .ok();
            }
            // Switching a live checkout to read-only meaning would disable
            // its own fill. Only configure this for a published-only reader.
            if let Some(fingerprint) = (!self.watched)
                .then(|| {
                    lent.as_mut()
                        .and_then(|model| model.fingerprint(&config.semantic).ok())
                })
                .flatten()
            {
                if let Err(error) = self
                    .checkout
                    .read_meaning_only(&config.semantic, &fingerprint)
                {
                    crate::slog_warn!(
                        "data layer cannot read the meaning plane of {}: {error}",
                        self.checkout.root().display()
                    );
                }
            }
        }
        *self.engine.semantic_embedding_model().lock() = lent;
        let response = self.dispatch_query(req);
        let returned = self.engine.semantic_embedding_model().lock().take();
        if can_borrow {
            let mut model = ctx.semantic_embedding_model().lock();
            if model.is_none() {
                *model = returned;
            }
        }
        response
    }

    fn dispatch_query(
        &self,
        req: &crate::protocol::RawRequest,
    ) -> (crate::protocol::Response, usize) {
        let response = (self.dispatch)(req, &self.engine);
        let drift = self
            .checkout
            .view()
            .map_or(0, |view| view.changed_paths().len());
        (response, drift)
    }
}
