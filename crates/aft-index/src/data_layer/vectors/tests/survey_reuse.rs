//! A survey copies what an earlier one found for unchanged files. Its result
//! must be what reading every file's chunk map again would give.

use super::*;

/// Embeds every text except the named symbol's own chunk.
fn fill_refusing(plane: &VectorPlane, symbol: &str) -> Vec<String> {
    let mut sent = Vec::new();
    let prefix = format!("name:{symbol} ");
    plane
        .fill(
            &mut |texts: Vec<String>| {
                crate::semantic_index::report_build_rows_for_test(&texts, |text| {
                    text.starts_with(&prefix)
                        .then(|| "provider refused the input".to_string())
                });
                sent.extend(texts.iter().cloned());
                Ok(texts
                    .iter()
                    .map(|text| {
                        if text.starts_with(&prefix) {
                            Vec::new()
                        } else {
                            vector_of(text)
                        }
                    })
                    .collect())
            },
            FillBudget {
                max_batch: 5,
                files_per_round: 100,
            },
            &mut |_| {},
        )
        .unwrap();
    sent
}

/// Surveys the checkout's current view through the plane's cache, checks the
/// result against a survey that reuses nothing, and returns how many chunk
/// maps each read.
fn survey_both_ways(plane: &VectorPlane) -> (usize, usize) {
    let map_loads = |run: &mut dyn FnMut()| {
        SURVEY_MAP_LOADS.with(|loads| loads.set(0));
        run();
        SURVEY_MAP_LOADS.with(std::cell::Cell::get)
    };
    let view = plane.checkout.view().unwrap();
    let loaded = Arc::clone(&plane.loaded.lock().unwrap());
    let (mut reused, mut fresh) = (None, None);
    let reused_loads = map_loads(&mut || reused = Some(plane.snapshot(&view).unwrap().members));
    let fresh_loads = map_loads(&mut || {
        fresh = Some(Members::build(&view, &loaded, plane.max_files, None, None).unwrap());
    });
    let (reused, fresh) = (reused.unwrap(), fresh.unwrap());
    let files = |members: &Members| {
        members
            .files
            .iter()
            .map(|file| {
                (
                    file.path.clone(),
                    file.content,
                    file.holder,
                    file.members_end,
                    file.embedded,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(reused.coverage, fresh.coverage);
    assert_eq!(files(&reused), files(&fresh));
    let set = |members: &Members| members.set.as_ref().unwrap().members();
    assert_eq!(set(&reused), set(&fresh));
    assert_eq!(reused.partial, fresh.partial);
    assert_eq!(
        reused.past_cap_outside_closed_data,
        fresh.past_cap_outside_closed_data
    );
    (reused_loads, fresh_loads)
}

#[test]
fn a_survey_after_an_edit_matches_one_that_reads_every_file_again() {
    let store = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let checkout = bind(store.path(), dir.path());
    let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
    // One chunk of src/util.rs stays without a vector, with a reason that
    // only the file's stored details give.
    let sent = fill_refusing(&plane, "twin");
    let (_, every_file) = survey_both_ways(&plane);
    assert!(every_file > 2, "the project has several embedded files");
    assert_eq!(
        plane
            .coverage(&checkout.view().unwrap())
            .unwrap()
            .chunks_failed
            .len(),
        1
    );

    let original = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
    for (path, content) in [
        // Changed content: the file waits for vectors.
        ("src/lib.rs", Some("pub fn edited() {}\n")),
        // A file ahead of every other moves all later positions.
        ("a_first.rs", Some("pub fn first() {}\n")),
        ("web/app.ts", None),
        // The stored content comes back, so its chunk map is found again.
        ("src/lib.rs", Some(original.as_str())),
    ] {
        match content {
            Some(content) => write(dir.path(), path, content),
            None => std::fs::remove_file(dir.path().join(path)).unwrap(),
        }
        checkout.record_paths(&[path.as_bytes().to_vec()]).unwrap();
        let restored = usize::from(content == Some(original.as_str()));
        let (reused, _) = survey_both_ways(&plane);
        // Only src/util.rs, which is not fully embedded, and a file whose
        // content the earlier survey did not have are read.
        assert_eq!(reused, 1 + restored, "after changing {path}");
    }

    // A newer segment holds the embedded texts again, so every chunk's vector
    // is found there although no file changed.
    let mut vectors = VectorSectionsBuilder::new(producer().model).unwrap();
    for text in sent.iter().filter(|text| !text.starts_with("name:twin ")) {
        vectors
            .add_vector(TextDigest::of(text.as_bytes()), &vector_of(text))
            .unwrap();
    }
    publish_vectors(&checkout, vectors).unwrap();
    plane.refresh().unwrap();
    survey_both_ways(&plane);
}
