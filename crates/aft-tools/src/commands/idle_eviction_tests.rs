//! Evicting an idle project folder gives back what its queries cached, and a
//! folder that is used again answers as it did before.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::callgraph_side_copies_tests::{
    callers, git, read_deny_graph, read_deny_queries, settled, Fixture,
};
use crate::context::AppContext;
use crate::protocol::Response;

const FOLDERS: usize = 5;
const EXTRA_FILES: usize = 400;

/// What the memory census counts, in bytes, for the owners that eviction
/// must empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    symbol_table: u64,
    admission: u64,
}

fn held(ctx: &AppContext) -> Held {
    let census = ctx.memory_root_snapshot();
    assert_eq!(census.symbols.status, "ready");
    // The rules that identify a policy are not measured, and the plane says so
    // as long as it counts any policy.
    let policies = census.callgraph.counts["admission_policies"];
    let (status, gaps): (_, &[&str]) = if policies > 0 {
        ("partial", &["admission_policy_rules"])
    } else {
        ("estimated", &[])
    };
    assert_eq!(census.callgraph.bytes_status, status);
    assert_eq!(census.callgraph.not_estimated, gaps);
    Held {
        symbol_table: census.symbols.counts["table_bytes"],
        admission: census.callgraph.counts["admission_bytes"],
    }
}

/// Every operation's reply, its notices included.
fn replies(ctx: &AppContext, public: &Path) -> Vec<String> {
    settled(|| callers(ctx, public));
    read_deny_queries(ctx, public)
        .into_iter()
        .map(|(op, response)| format!("{op}: {response:?}"))
        .collect()
}

/// Loads the symbols of every file in the folder, as a session's start does.
fn load_symbols(ctx: &AppContext) {
    let view = ctx.data_checkout().unwrap().view().expect("bound checkout");
    let cache = ctx.symbol_cache();
    let generation = cache.read().unwrap().generation();
    let loaded = crate::data_layer::outline::prewarm(&view, &cache, generation, &|| false).unwrap();
    assert!(!loaded.stopped, "{loaded:?}");
}

/// A repository whose sessions may not read `src/private.rs`, with enough
/// files for its per-file tables to outweigh everything else a query keeps.
fn repository() -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let extra = f.main.join("src/extra");
    std::fs::create_dir(&extra).unwrap();
    for file in 0..EXTRA_FILES {
        std::fs::write(
            extra.join(format!("file_{file}.rs")),
            format!("pub fn extra_{file}() {{}}\n"),
        )
        .unwrap();
    }
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "--quiet", "-m", "extra files"]);
    (f, public, private)
}

#[test]
fn evicted_folders_hold_no_symbol_table_or_admission_state_and_answer_the_same_again() {
    let (f, public, private) = repository();
    let public = public.strip_prefix(&f.main).unwrap().to_path_buf();
    let private = private.strip_prefix(&f.main).unwrap().to_path_buf();
    let folders = (0..FOLDERS)
        .map(|folder| {
            let root = f.main.with_file_name(format!("folder-{folder}"));
            let target = root.display().to_string();
            git(
                &f.main,
                &["worktree", "add", "--quiet", "--detach", &target],
            );
            let ctx = f.context_of(&root);
            ctx.update_config(|config| config.sandbox.read_deny.push(root.join(&private)));
            (root, ctx)
        })
        .collect::<Vec<_>>();

    let mut before = Vec::new();
    for (root, ctx) in &folders {
        before.push(replies(ctx, &root.join(&public)));
        load_symbols(ctx);
        let held = held(ctx);
        assert!(
            held.symbol_table > 0 && held.admission > 0,
            "nothing to give back: {held:?}"
        );
        eprintln!("{} holds {held:?} before eviction", root.display());
    }
    for (root, ctx) in &folders {
        assert!(ctx.try_evict_idle_artifacts(), "{}", root.display());
        // A policy that was never asked about owns no table at all.
        assert_eq!(
            held(ctx),
            Held {
                symbol_table: 0,
                admission: 0
            },
            "{}",
            root.display()
        );
    }
    for ((root, ctx), before) in folders.iter().zip(before) {
        assert_eq!(replies(ctx, &root.join(&public)), before);
        load_symbols(ctx);
        assert!(held(ctx).symbol_table > 0);
    }
}

/// Eviction either takes everything or nothing: while a request is settling
/// which files it may read, or reading symbols, the folder keeps all it has.
#[test]
fn eviction_leaves_a_folder_in_use_whole() {
    use aft_engine::context::external_checkouts::ViewAdmission;

    let (f, public, private) = repository();
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));
    let before = replies(&ctx, &public);
    load_symbols(&ctx);
    let full = held(&ctx);
    let checkout = std::sync::Arc::downgrade(&ctx.data_checkout().unwrap());

    std::thread::scope(|scope| {
        let (computing, started) = mpsc::channel();
        let (release, parked) = mpsc::channel::<()>();
        let counts = ctx.session_callgraph_read_counts();
        let ctx = &ctx;
        scope.spawn(move || {
            counts.view_admission(ctx, "settling", "settling", "view".into(), |_| {
                computing.send(()).unwrap();
                let _ = parked.recv();
                ViewAdmission {
                    verdicts: Default::default(),
                    dynamic: Vec::new(),
                    static_denied: 0,
                    static_denied_graph: 0,
                    uncheckable: 0,
                }
            });
        });
        started
            .recv_timeout(Duration::from_secs(30))
            .expect("the request started settling admission");
        assert!(!ctx.try_evict_idle_artifacts());
        drop(release);
    });
    assert!(held(&ctx).admission >= full.admission);

    let reading = ctx.symbol_cache();
    let reading = reading.read().unwrap();
    assert!(!ctx.try_evict_idle_artifacts());
    drop(reading);
    assert_eq!(held(&ctx).symbol_table, full.symbol_table);
    assert!(
        checkout.upgrade().is_some(),
        "a refused eviction dropped the checkout"
    );

    assert!(ctx.try_evict_idle_artifacts());
    assert_eq!(replies(&ctx, &public), before);
}

/// Queries that race evictions answer as if no eviction had happened; the
/// only other reply is that the call graph is still loading.
#[test]
fn queries_racing_evictions_answer_the_same() {
    let (f, public, private) = repository();
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));
    let rendered = |response: Response| {
        (response.data["code"] != "callgraph_building").then(|| format!("{response:?}"))
    };
    let expected = rendered(settled(|| callers(&ctx, &public))).unwrap();

    let done = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(60);
    let (evicted, answered) = std::thread::scope(|scope| {
        let evictions = scope.spawn(|| {
            let mut evicted = 0;
            while !done.load(Ordering::Acquire) {
                evicted += usize::from(ctx.try_evict_idle_artifacts());
                std::thread::sleep(Duration::from_millis(1));
            }
            evicted
        });
        let mut answered = 0;
        while answered < 40 && Instant::now() < deadline {
            if let Some(answer) = rendered(callers(&ctx, &public)) {
                if answer != expected {
                    done.store(true, Ordering::Release);
                    assert_eq!(answer, expected);
                }
                answered += 1;
            }
        }
        done.store(true, Ordering::Release);
        (evictions.join().unwrap(), answered)
    });
    eprintln!("{answered} answers raced {evicted} evictions");
    assert!(evicted > 0 && answered > 0);
}
