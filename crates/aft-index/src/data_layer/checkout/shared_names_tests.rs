//! The lists with one entry per file share the files' names, also between
//! two checkouts of one repository, and stay as small as they are.

use super::*;
use aft_store::names::PathName;

mod engine_files;

const FILES: usize = 400;

fn path(index: usize) -> String {
    format!("src/module_{:02}/file_{index:03}.rs", index % 20)
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The names of `checkout`'s state, stored slices and TODO counts, in path
/// order each.
fn lists(checkout: &Checkout) -> [Vec<PathName>; 3] {
    let view = checkout.view().unwrap();
    let state = view.current_state().paths().iter();
    let state = state.map(|record| record.path.clone()).collect::<Vec<_>>();
    let paths = state.iter().map(|path| path.to_vec()).collect::<Vec<_>>();
    checkout
        .todo_counts(&view, &paths, crate::search_index::DEFAULT_MAX_FILE_SIZE)
        .unwrap();
    [
        state,
        view.published.graph.names().cloned().collect(),
        checkout
            .todo_counts
            .lock()
            .unwrap()
            .names()
            .cloned()
            .collect(),
    ]
}

/// Whether both hold the same names in the same allocations.
fn same(a: &[PathName], b: &[PathName]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| std::ptr::eq(&**a, &**b))
}

#[test]
fn two_checkouts_and_all_their_lists_share_names_and_stay_small() {
    use aft_store::heap::{HeapBytes as _, Seen};
    let temp = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(16 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"shared-names"));
    let [first, second] = ["first", "second"].map(|name| {
        let root = temp.path().join(name);
        for index in 0..FILES {
            let marker = if index % 20 == 0 {
                "// TODO: later\n"
            } else {
                ""
            };
            write(
                &root,
                &path(index),
                &format!("{marker}pub fn f{index}() {{}}\n"),
            );
        }
        let checkout = Checkout::bind(
            Arc::clone(&layer),
            &temp.path().join("store"),
            family,
            &root,
        )
        .unwrap();
        checkout.build().unwrap();
        checkout
    });
    let before = lists(&second);
    for list in lists(&first).iter().chain(&before) {
        assert_eq!(list.len(), FILES);
        assert!(same(list, &before[0]));
    }
    for checkout in [&first, &second] {
        let view = checkout.view().unwrap();
        let graph = view.published.graph.list_bytes();
        assert!(graph <= 78 * FILES, "slices: {} a file", graph / FILES);
        let todos = checkout.todo_counts.heap_bytes(&mut Seen::new());
        assert!(todos <= 52 * FILES, "TODO counts: {} a file", todos / FILES);
        let state = view.state().heap_bytes(&mut Seen::new());
        assert!(state <= 148 * FILES, "state: {} a file", state / FILES);
    }

    // The symbols each checkout's outline and zoom read from memory.
    for checkout in [&first, &second] {
        let cache = Arc::new(std::sync::RwLock::new(crate::parser::SymbolCache::new()));
        let view = checkout.view().unwrap();
        let generation = cache.read().unwrap().generation();
        let report = crate::data_layer::outline::prewarm(&view, &cache, generation, &|| false);
        assert_eq!(report.unwrap().loaded, FILES as u64);
        let cache = cache.read().unwrap();
        assert!(same(&cache.names_for_test(), &before[0]));
        let symbols = cache.estimated_memory().estimated_bytes.unwrap() as usize;
        assert!(symbols <= 64 * FILES, "symbols: {} a file", symbols / FILES);
    }

    // An edit, a deletion and a rename in one checkout, before and after they
    // are published.
    let (edited, deleted, renamed) = (path(1), path(2), path(3));
    let new = "src/module_03/renamed.rs".to_string();
    write(&first.root, &edited, "// FIXME: now\npub fn edited() {}\n");
    std::fs::remove_file(first.root.join(&deleted)).unwrap();
    std::fs::rename(first.root.join(&renamed), first.root.join(&new)).unwrap();
    let changed = [&edited, &deleted, &renamed, &new].map(|path| path.clone().into_bytes());
    first.record_paths(&changed).unwrap();
    let mut expected = (0..FILES).map(path).collect::<BTreeSet<_>>();
    expected.remove(&deleted);
    expected.remove(&renamed);
    expected.insert(new.clone());
    let texts = |names: &[PathName]| {
        names
            .iter()
            .map(|name| name.to_str().unwrap().to_string())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(texts(&lists(&first)[0]), expected);
    first.refresh_callgraph().unwrap();
    first.publish_changes().unwrap();
    let [state, graph, todos] = lists(&first);
    assert_eq!(texts(&state), expected);
    assert!(same(&graph, &state));
    // The counts keep the files that are gone; nobody asks for those.
    assert!(texts(&todos).is_superset(&expected));
    let view = first.view().unwrap();
    let markers = first
        .todo_counts(&view, &[edited.into_bytes(), new.into_bytes()], 1 << 20)
        .unwrap()
        .into_iter()
        .map(|counts| match counts {
            PathTodoCounts::Recorded(Some(summary)) => summary.counts.map(|counts| counts.total),
            other => panic!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(markers, [Some(1), Some(0)]);
    // The other checkout still has its own files, under the same names.
    for (list, before) in lists(&second).iter().zip(&before) {
        assert!(same(list, before));
    }
}
