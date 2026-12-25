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
