//! Evicting a project folder gives back its applicability walks.

use super::*;

const FOLDERS: usize = 4;

fn folder(name: &str) -> (tempfile::TempDir, PathBuf, Arc<AppContext>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join(name);
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    for file in 0..50 {
        std::fs::write(root.join(format!("file_{file}.rs")), "fn f() {}\n").unwrap();
    }
    let config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    let ctx = Arc::new(AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config.clone(),
    ));
    ctx.set_config(config);
    settle(&ctx);
    (temp, root, ctx)
}

fn settle(ctx: &AppContext) {
    assert!(ctx.wait_for_project_applicability(Duration::from_secs(30)));
}

fn evict(ctx: &Arc<AppContext>) {
    ctx.mark_subc_unbound();
    assert!(ctx.try_evict_idle_artifacts());
    ctx.release_idle_reopenable_resources_in_background()
        .join()
        .unwrap();
}

fn servers(root: &Path, ctx: &AppContext) -> Vec<crate::lsp::roots::ServerKey> {
    let walk = crate::lsp::manager::walk_applicable_area(root, None, &ctx.config(), None).unwrap();
    ctx.lsp()
        .classify_applicable_servers(walk, &ctx.config())
        .server_keys
}

#[test]
fn evicted_folders_hold_no_applicability_walks_and_find_the_same_servers_again() {
    let folders = (0..FOLDERS)
        .map(|index| folder(&format!("folder-{index}")))
        .collect::<Vec<_>>();
    let held = |root: &Path| crate::lsp::retained_applicability_bytes(root);
    let before = folders
        .iter()
        .map(|(_, root, ctx)| {
            assert!(held(root) > 0, "no walk is cached for {}", root.display());
            servers(root, ctx)
        })
        .collect::<Vec<_>>();
    assert!(!before[0].is_empty());

    let (evicted, kept) = folders.split_at(FOLDERS - 1);
    for (_, root, ctx) in evicted {
        evict(ctx);
        assert_eq!(held(root), 0, "{}", root.display());
        assert!(
            ctx.lsp().has_project_applicability(),
            "the recorded servers must survive for the folder's return"
        );
    }
    assert!(held(&kept[0].1) > 0, "a folder in use lost its walk");

    for ((_, root, ctx), before) in folders.iter().zip(&before) {
        ctx.mark_subc_bound();
        ctx.set_config((*ctx.config()).clone());
        settle(ctx);
        assert_eq!(&servers(root, ctx), before);
        assert!(held(root) > 0, "a returning folder caches its walk again");
    }
}

#[test]
fn a_rebind_waits_while_walks_are_taken_but_not_while_they_are_freed() {
    let (_temp, root, ctx) = folder("rebound");
    let held = || crate::lsp::retained_applicability_bytes(&root);
    ctx.mark_subc_unbound();
    // A rebind between the check and the change finishes there unless the
    // lifecycle lock holds it back.
    let taken = ctx.take_idle_applicability_walks(|| {
        if ctx.try_subc_unbound_quiesced().is_some() {
            ctx.mark_subc_bound();
        }
    });
    assert!(
        ctx.subc_unbound_quiesced(),
        "a rebind finished before the walks were taken"
    );
    assert!(taken.as_ref().is_some_and(|walks| walks.count() > 0));
    assert_eq!(held(), 0);
    // The walks are still to be freed here, and a rebind does not wait.
    assert_eq!(ctx.try_subc_unbound_quiesced(), Some(true));
    ctx.mark_subc_bound();
    drop(taken);

    ctx.set_config((*ctx.config()).clone());
    settle(&ctx);
    assert!(held() > 0);
    assert!(ctx
        .take_idle_applicability_walks(|| panic!("a bound root was admitted"))
        .is_none());
    assert!(held() > 0, "a bound root lost its walks");
}

/// A walk can be waiting to start when its folder is evicted, or be asked for
/// by a change that is reported late. Whatever asked for it, it leaves nothing.
#[test]
fn a_walk_that_outlives_its_folder_releases_its_result() {
    let ask: [(&str, fn(&AppContext)); 3] = [
        ("a file change", |ctx| {
            ctx.refresh_applicability_after_change(ctx.config());
            // Without a language server only a waiting caller starts the walk.
            ctx.wait_for_project_applicability(Duration::ZERO);
        }),
        ("a configuration", |ctx| {
            ctx.refresh_applicability_for_config(ctx.config(), false)
        }),
        ("a new root", |ctx| {
            ctx.refresh_applicability_for_config(ctx.config(), true)
        }),
    ];
    for (what, ask) in ask {
        let (_temp, root, ctx) = folder("late");
        let walks = ctx.hold_project_applicability_walks_for_test();
        ask(&ctx);
        evict(&ctx);
        assert!(ctx.project_applicability_walk_running());
        drop(walks);
        settle(&ctx);
        let held = || crate::lsp::retained_applicability_bytes(&root);
        assert_eq!(held(), 0, "asked for by {what}");

        ctx.refresh_applicability_after_change(ctx.config());
        settle(&ctx);
        assert_eq!(held(), 0, "asked for after the eviction");
    }
}
