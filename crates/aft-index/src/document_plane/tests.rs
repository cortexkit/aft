use super::*;

#[test]
fn document_plane_uses_the_same_vector_after_a_move_but_not_for_a_new_model() {
    let cache = tempfile::tempdir().unwrap();
    let first = cache.path().join("first");
    let second = cache.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let store = Store::open(cache.path()).unwrap();
    let text = PassageKey::of("rent.txt\nMove-out conditions");
    let other = PassageKey::of("another.txt\nThings to bring to the office");
    let priority = HashMap::new();
    store
        .publish(
            &first,
            "first-model",
            vec![
                (
                    "rent.txt".into(),
                    Some(PreparedFile::new(&[text], vec![text])),
                ),
                (
                    "another.txt".into(),
                    Some(PreparedFile::new(&[other], vec![other])),
                ),
            ],
            HashMap::from([(text, vec![1.0, 0.0]), (other, vec![0.0, 1.0])]),
            &priority,
            None,
        )
        .unwrap();
    let membership = store.membership(&second, "first-model").unwrap();
    let reuse = store.vectors(membership).unwrap().unwrap();
    assert!(reuse.missing(&[text]).is_empty());
    let second = store
        .publish(
            &second,
            "first-model",
            vec![(
                "elsewhere/rent.txt".into(),
                Some(PreparedFile::new(&[text], vec![text])),
            )],
            HashMap::new(),
            &priority,
            Some(&reuse),
        )
        .unwrap();
    let view = store.vectors(second.clone()).unwrap().unwrap();
    let ranked = view.closest(&[1.0, 0.0], 10, |_| true).unwrap();
    assert_eq!(ranked.len(), 1);
    assert_eq!(ranked[0].file, Path::new("elsewhere/rent.txt"));
    assert!(view.closest(&[1.0, 0.0], 10, |_| false).unwrap().is_empty());
    let second_model = store.membership(&second.root, "other-model").unwrap();
    assert!(store.vectors(second_model).unwrap().is_none());
    assert!(!cache.path().join("data").exists());
}

#[test]
fn document_plane_prepared_mark_is_the_passage_digest_not_the_file_hash() {
    let file = Path::new("a.pdf");
    let old = PassageKey::of("a.pdf\npage 1\nOriginal text");
    let new = PassageKey::of("a.pdf\npage 1\nOriginal text\nLater recognized words");
    let mut membership = Membership::new(PathBuf::from("unused"), "model".into());
    membership
        .files
        .insert(file.to_owned(), PreparedFile::new(&[old], vec![old]));
    assert!(membership.prepared(file, &PreparedFile::new(&[old], vec![old])));
    assert!(!membership.prepared(file, &PreparedFile::new(&[new], vec![old])));
    assert!(!membership.prepared(file, &PreparedFile::new(&[old], Vec::new())));
}

#[test]
fn document_plane_cleaner_cannot_lose_a_vector_in_a_concurrent_move() {
    let cache = tempfile::tempdir().unwrap();
    let old = cache.path().join("gone");
    let new = cache.path().join("current");
    std::fs::create_dir(&old).unwrap();
    std::fs::create_dir(&new).unwrap();
    let store = Store::open(cache.path()).unwrap();
    let key = PassageKey::of("rent.txt\nMove-out conditions");
    let priority = HashMap::new();
    let earlier = store
        .publish(
            &old,
            "model",
            vec![(
                "rent.txt".into(),
                Some(PreparedFile::new(&[key], vec![key])),
            )],
            HashMap::from([(key, vec![1.0, 0.0])]),
            &priority,
            None,
        )
        .unwrap();
    let pinned = store.vectors(earlier).unwrap().unwrap();
    std::fs::remove_dir(old).unwrap();
    let hour = 60 * 60 * 1000;
    store
        .clean_at(
            std::time::Duration::from_secs(86_400),
            super::disk::clock_ms() + 2 * hour,
        )
        .unwrap();
    assert!(store
        .vectors(store.membership(&new, "model").unwrap())
        .unwrap()
        .is_none());
    let moved = store
        .publish(
            &new,
            "model",
            vec![(
                "rent.txt".into(),
                Some(PreparedFile::new(&[key], vec![key])),
            )],
            HashMap::new(),
            &priority,
            Some(&pinned),
        )
        .unwrap();
    assert!(store
        .vectors(moved)
        .unwrap()
        .unwrap()
        .missing(&[key])
        .is_empty());
}
