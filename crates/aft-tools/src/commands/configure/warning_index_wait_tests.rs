//! The missing-tool warnings of a project that is just being opened list its
//! files from the index. The thread that collects them starts before the index
//! has bound the project and published its file list.

use super::*;
use crate::commands::configure::{settled_warning_installer, warning_index_wait};
use aft_engine::test_bridge::display_data::data_layer::{checkout, runtime, surfaces};

/// Far above what the tests need: a test that waits it out has failed.
const LONG: Duration = Duration::from_secs(120);

struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

fn project() -> Project {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path()).join("project");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("app.py"), "print(1)\n").unwrap();
    Project { _temp: temp, root }
}

fn context(root: &Path) -> AppContext {
    crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            ..Config::default()
        },
    )
}

struct Found {
    languages: HashSet<LangId>,
    /// Entries the discovery's own walk visited; 0 when it did not walk.
    walked: usize,
    took: Duration,
}

/// Runs the discovery on a thread of its own, as configure does, and tells
/// when it is about to look for the files.
fn discover(
    root: &Path,
    generation: &Arc<AtomicU64>,
    index_wait: Duration,
) -> (
    crossbeam_channel::Receiver<()>,
    std::thread::JoinHandle<Found>,
) {
    let (starting, started) = crossbeam_channel::bounded(1);
    let root = root.to_path_buf();
    let generation = Arc::clone(generation);
    let thread = std::thread::spawn(move || {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let work = ConfigureWarningWork {
            installer_root: root.clone(),
            installer: settled_warning_installer(&root),
            config: Arc::new(Config {
                project_root: Some(root.clone()),
                ..Config::default()
            }),
            root,
            generation_flag: generation,
            generation: 1,
            tx,
            session_id: None,
            index_wait,
        };
        let entries = || crate::callgraph::PROJECT_WALK_ENTRIES.with(std::cell::Cell::get);
        let before = entries();
        let began = Instant::now();
        let discovery = Discovery::collect(&work, &mut |boundary| {
            if boundary == WarningBoundary::Walking {
                starting.send(()).unwrap();
            }
        });
        Found {
            languages: discovery.languages,
            walked: entries() - before,
            took: began.elapsed(),
        }
    });
    (started, thread)
}

#[test]
fn warnings_of_a_project_being_opened_wait_for_its_text_index_and_do_not_walk() {
    assert!(warning_index_wait().is_zero(), "unit tests do not wait");
    let project = project();
    let generation = Arc::new(AtomicU64::new(1));
    let (started, thread) = discover(&project.root, &generation, LONG);
    started.recv_timeout(LONG).unwrap();

    // The checkout is bound first and publishes later, and its call graph is
    // left unbuilt, as in a worker's checkout nobody has asked about.
    let _no_graph = checkout::hold_call_graph_for_test(&project.root);
    let unpublished = runtime::hold_builds_for_test(&project.root);
    let ctx = context(&project.root);
    ctx.set_canonical_cache_root(project.root.clone());
    let bound = ctx.data_checkout();
    drop(unpublished);
    surfaces::serve_text_only_for_test(&ctx);

    let found = thread.join().unwrap();
    let bound = bound.or_else(|| ctx.data_checkout()).unwrap();
    assert!(!bound.view().unwrap().status().callgraph_published);
    assert_eq!(found.walked, 0, "the index lists the files");
    assert!(found.took < LONG);
    assert_eq!(
        found.languages,
        HashSet::from([LangId::Rust, LangId::Python])
    );
}

/// A large project's text index takes longer than the limit, which is only
/// for an index that is not coming.
#[test]
fn warnings_wait_for_a_text_index_that_is_being_built_however_long_it_takes() {
    const LIMIT: Duration = Duration::from_millis(100);
    let project = project();
    let unpublished = runtime::hold_builds_for_test(&project.root);
    let ctx = context(&project.root);
    ctx.set_canonical_cache_root(project.root.clone());
    let bound = ctx.data_checkout().unwrap();
    assert!(bound.first_text_building());
    let generation = Arc::new(AtomicU64::new(1));
    let (started, thread) = discover(&project.root, &generation, LIMIT);
    started.recv_timeout(LONG).unwrap();
    std::thread::sleep(LIMIT * 5);
    assert!(!thread.is_finished(), "the index is still being built");

    // A comparison with the disk can have to wait for the call graph, which
    // nobody may ever ask for. The list is new, so it is used without.
    let _no_graph = checkout::hold_call_graph_for_test(&project.root);
    bound.checkout().begin_rescan();
    drop(unpublished);
    surfaces::serve_text_only_for_test(&ctx);
    let found = thread.join().unwrap();
    assert_eq!(found.walked, 0, "the index lists the files");
    assert_eq!(
        found.languages,
        HashSet::from([LangId::Rust, LangId::Python])
    );

    // The same list is not new for a project that is opened later. The
    // checkout's own comparison with the disk may end meanwhile and make the
    // list usable, so this keeps saying that one is running.
    bound.checkout().begin_rescan();
    let (_started, thread) = discover(&project.root, &generation, LIMIT);
    while !thread.is_finished() {
        bound.checkout().begin_rescan();
        std::thread::yield_now();
    }
    assert!(thread.join().unwrap().walked > 0);
}

#[test]
fn warnings_walk_at_once_when_the_index_is_off() {
    use aft_engine::data_layer::bound_checkouts::{note_root, RootKind};
    let project = project();
    let generation = Arc::new(AtomicU64::new(1));
    let (started, thread) = discover(&project.root, &generation, LONG);
    started.recv_timeout(LONG).unwrap();
    note_root(&project.root, RootKind::Withheld);
    let found = thread.join().unwrap();
    assert!(found.walked > 0);
    assert!(found.took < LONG);
    assert_eq!(
        found.languages,
        HashSet::from([LangId::Rust, LangId::Python])
    );
}

#[test]
fn warnings_walk_when_the_index_does_not_come_in_time() {
    let project = project();
    let generation = Arc::new(AtomicU64::new(1));
    let (_started, thread) = discover(&project.root, &generation, Duration::from_millis(50));
    let found = thread.join().unwrap();
    assert!(found.walked > 0);
    assert!(found.took >= Duration::from_millis(50));
}

#[test]
fn a_newer_configure_ends_the_wait() {
    let project = project();
    let generation = Arc::new(AtomicU64::new(1));
    let (started, thread) = discover(&project.root, &generation, LONG);
    started.recv_timeout(LONG).unwrap();
    generation.store(2, Ordering::SeqCst);
    assert!(thread.join().unwrap().took < LONG);
}
