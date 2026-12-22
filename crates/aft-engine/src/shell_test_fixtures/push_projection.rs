//! Shared populated context for push-projection regressions; no real LSP tools are required.
use crate::bash_background::{
    persistence::{task_paths, write_task, PersistedTask},
    BgTaskStatus,
};
use crate::context::{App, AppContext};
use aft_inspect::inspect::compatibility_test::InspectManagerTest as _;
use aft_shell::test_bridge::BgTaskRegistryTestExt as _;
#[cfg(test)]
use std::path::PathBuf;
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

pub struct BusyRoot {
    pub(crate) ctx: Arc<AppContext>,
    pub(crate) _app: Arc<App>,
    pub(crate) _contexts: Vec<Arc<AppContext>>,
    #[cfg(test)]
    pub(crate) root: PathBuf,
    #[cfg(test)]
    pub(crate) storage: PathBuf,
    #[cfg(test)]
    pub(crate) key: String,
    _dir: tempfile::TempDir,
}

pub fn busy_root() -> MutexGuard<'static, BusyRoot> {
    static FIXTURE: OnceLock<Mutex<BusyRoot>> = OnceLock::new();
    FIXTURE
        .get_or_init(|| Mutex::new(build()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn build() -> BusyRoot {
    let dir = tempfile::tempdir().unwrap();
    // Configure resolves the folder too; on macOS the temp folder is a link.
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let storage = base.join("storage");
    let root = base.join("prefrontal");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let app = App::default_shared();
    app.set_open_route_count(90);
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.clone());
    config.storage_dir = Some(storage.clone());
    let ctx = Arc::new(AppContext::from_app(app.clone(), config));
    ctx.set_canonical_cache_root(root.clone());
    let _key = ctx.memoized_artifact_cache_key(&root);
    ctx.bind_status_context();
    app.register_memory_context(root.clone(), &ctx);
    for i in 0..256 {
        let task_id = format!("bash-{i:016x}");
        let paths = task_paths(&storage, "session", &task_id).unwrap();
        std::fs::create_dir_all(&paths.dir).unwrap();
        std::fs::write(&paths.stdout, format!("test {i} ... ok\n").repeat(64)).unwrap();
        std::fs::write(&paths.stderr, "").unwrap();
        let mut task = PersistedTask::starting(
            task_id,
            "session".into(),
            format!("cargo test -p prefrontal-routing-module --lib -- case_{i}"),
            root.clone(),
            Some(root.clone()),
            Some(30_000),
            true,
            true,
        );
        task.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task(&paths.json, &task).unwrap();
        ctx.bash_background()
            .insert_rehydrated_task(task, paths, true)
            .unwrap();
    }
    ctx.inspect_manager()
        .set_tier2_in_flight_for_test(crate::inspect_category::InspectCategory::DeadCode, true);
    *ctx.semantic_index_status().write().unwrap() = crate::context::SemanticIndexStatus::Building {
        stage: "embedding".into(),
        files: Some(6200),
        entries_done: Some(40_000),
        entries_total: Some(52_000),
    };
    // Views are gone; the fixture carries no checkout view or path status.
    for kind in [
        crate::lsp::registry::ServerKind::TypeScript(None),
        crate::lsp::registry::ServerKind::Rust,
        crate::lsp::registry::ServerKind::Python,
        crate::lsp::registry::ServerKind::Go,
        crate::lsp::registry::ServerKind::Bash,
    ] {
        let mut manager = ctx.lsp();
        let (client, _) = crate::lsp::manager::startup_fixture::spawn_client_for_test(
            &manager,
            kind,
            root.clone(),
            Path::new("/bin/cat"),
            &[],
            app.lsp_child_registry(),
            None,
        )
        .unwrap();
        manager.insert_client_for_test(client);
    }
    let mut contexts = vec![ctx.clone()];
    for i in 1..192 {
        let path = dir.path().join(format!(".local/share/cortexkit/alfonso/worktrees/c0c39eea197fcc68/9e09c29b1299fe1375199f0556d08a60e3160822e6787a583c0054270883aec9/bg_{i:016x}"));
        let mut config = crate::config::Config::default();
        config.project_root = Some(path.clone());
        config.storage_dir = Some(storage.clone());
        let other = Arc::new(AppContext::from_app(app.clone(), config));
        app.register_memory_context(path, &other);
        contexts.push(other);
    }
    app.publish_lifecycle_census(crate::lifecycle_census::collect(&app, &contexts));
    assert_eq!(
        aft_shell::bash_background::registry::test_support::task_count(ctx.bash_background()),
        256
    );
    assert_eq!(ctx.lsp_server_count(), 5);
    BusyRoot {
        ctx,
        _app: app,
        _contexts: contexts,
        #[cfg(test)]
        root,
        #[cfg(test)]
        storage,
        #[cfg(test)]
        key: _key,
        _dir: dir,
    }
}
