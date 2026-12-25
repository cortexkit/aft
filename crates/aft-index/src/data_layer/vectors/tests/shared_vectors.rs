//! Checkouts that read the same vector segments share what they find the
//! vectors by.

use super::*;

/// A checkout of its own over the same files, in the shared `store`.
fn sibling(store: &Path, layer: &Arc<DataLayer>, dir: &Path) -> (Arc<Checkout>, VectorPlane) {
    project(dir);
    let checkout = Checkout::bind(Arc::clone(layer), store, family(), dir).unwrap();
    checkout.build().unwrap();
    let checkout = Arc::new(checkout);
    let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
    (checkout, plane)
}

/// Two processes with different rules can use the same store. What one of them
/// may not read is read by the other when it opens the checkout, for every
/// index. The same happens after a restart when the person took a rule away.
#[test]
fn a_file_that_one_rule_leaves_out_is_read_under_another() {
    let store = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let text = "pub fn only_for_some() -> usize { crate::open_store(\"x\") }\n";
    write(dir.path(), "src/closed.rs", text);
    let open = |layer: DataLayer| {
        let layer = Arc::new(layer);
        let checkout = Checkout::bind(layer, store.path(), family(), dir.path()).unwrap();
        if checkout.needs_build() {
            checkout.build().unwrap();
        }
        checkout.refresh_callgraph().unwrap();
        let checkout = Arc::new(checkout);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        fill(&plane, &mut Recorder::default(), 100);
        (checkout, plane)
    };
    let closed = PathBuf::from("src/closed.rs");
    // The kind of its record, and whether the graph and the vectors have it.
    let known = |(checkout, plane): &(Arc<Checkout>, VectorPlane)| {
        let view = checkout.view().unwrap();
        let kind = view.current_state().get(b"src/closed.rs").unwrap().kind;
        let failed = plane.coverage(&view).unwrap().files_failed;
        let has_failed = failed.iter().any(|(path, _)| path.ends_with(&closed));
        (kind, view.callgraph_has_file("src/closed.rs"), !has_failed)
    };
    let refused = open(DataLayer::new(8 << 20, 2).checking_opened(|path, _| {
        if path.ends_with("src/closed.rs") {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }));
    assert_eq!(known(&refused), (PathKind::Unreadable, false, false));
    let allowed = open(DataLayer::new(8 << 20, 2));
    assert_eq!(known(&allowed), (PathKind::Text, true, true));
}

fn vectors_of(plane: &VectorPlane) -> Arc<StoredVectors> {
    Arc::clone(&plane.load().unwrap().vectors)
}

#[test]
fn checkouts_that_read_the_same_segments_share_them_and_answer_alone() {
    let store = tempfile::tempdir().unwrap();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let [(first, first_plane), (second, second_plane)] = dirs
        .each_ref()
        .map(|dir| sibling(store.path(), &layer, dir.path()));
    fill(&first_plane, &mut Recorder::default(), 100);
    let shared = vectors_of(&first_plane);
    assert!(Arc::ptr_eq(&shared, &vectors_of(&second_plane)));
    let answers = |checkout: &Checkout, plane: &VectorPlane| {
        let view = checkout.view().unwrap();
        queries()
            .iter()
            .map(|query| {
                let found = plane.search(&view, query, 20, &|_| true).unwrap();
                found
                    .results
                    .into_iter()
                    .map(|result| (result.name, result.start_line, result.score.to_bits()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let before = answers(&second, &second_plane);
    assert_eq!(answers(&first, &first_plane), before);

    // New text in one checkout makes a segment. The other keeps reading the
    // ones it loaded until it looks for newer ones, then shares again.
    write(dirs[0].path(), "src/new.rs", "pub fn brand_new() {}\n");
    first.record_paths(&[b"src/new.rs".to_vec()]).unwrap();
    fill(&first_plane, &mut Recorder::default(), 100);
    let newer = vectors_of(&first_plane);
    assert!(!Arc::ptr_eq(&shared, &newer));
    let held = Arc::clone(&second_plane.loaded.lock().unwrap().vectors);
    assert!(Arc::ptr_eq(&shared, &held));
    assert!(Arc::ptr_eq(&newer, &vectors_of(&second_plane)));
    assert_eq!(answers(&second, &second_plane), before);

    // Nothing but the checkouts keeps a set.
    let gone = Arc::downgrade(&shared);
    drop((shared, held));
    // The members of the last search belong to the newer set by now.
    assert!(gone.upgrade().is_none());

    // The same files opened through another block cache are not shared.
    let other_layer = Arc::new(DataLayer::new(8 << 20, 2));
    let dir = tempfile::tempdir().unwrap();
    let (_, apart) = sibling(store.path(), &other_layer, dir.path());
    assert!(!Arc::ptr_eq(&newer, &vectors_of(&apart)));
    assert_eq!(newer.open.len(), vectors_of(&apart).open.len());
}
