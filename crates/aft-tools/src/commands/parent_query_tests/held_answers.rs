//! What a parent folder's grep holds in memory while the answers of its
//! repositories wait for each other.

use super::*;
use crate::parent_search::query::held_answers_for_test as held_answers;

const CHILDREN: usize = 4;
/// Rows a reply may keep, instead of the 100,000 of a real one.
const CAP: usize = 400;
const DENSE: &str = "HELD_ANSWERS_DENSE_TOKEN";
const DENSE_ROWS: usize = 300;
const SPARSE: &str = "HELD_ANSWERS_SPARSE_TOKEN";
const WIDE: &str = "HELD_ANSWERS_WIDE_TOKEN";

/// The reply when `threads` repositories are searched at once.
fn grep_with(threads: usize, ctx: &AppContext, pattern: &str) -> Value {
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|index| format!("aft-rayon-held-answers-{index}"))
        .num_threads(threads)
        .build()
        .unwrap();
    let mut reply = pool.install(|| grep(ctx, pattern));
    reply["search_ms"] = Value::Null;
    reply
}

#[test]
fn a_parent_grep_holds_few_rows_of_the_repositories_that_wait_their_turn() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let root = base.join("projects");
    let storage = base.join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    for index in 0..CHILDREN {
        let child = root.join(format!("child-{index}"));
        bare_repo(&child, index);
        for file in 0..3 {
            write(
                &child,
                &format!("dense-{file}.txt"),
                &format!("{DENSE}\n").repeat(DENSE_ROWS / 3),
            );
        }
        write(&child, "sparse.txt", &format!("{SPARSE}\n").repeat(5));
        write(
            &child,
            "wide.txt",
            &format!("{WIDE} {}\n", "x".repeat(300)).repeat(50),
        );
    }
    let parent = {
        let _git = crate::test_env::hermetic_git_env_guard();
        configure(&root, &storage, false)
    };
    parent_session(&parent).pause_refresh(true);
    settled(
        || grep(&parent, BARE),
        |reply| reply["index_status"] == "Ready" && matched_files(reply).len() == CHILDREN,
    );
    crate::commands::grep::work_probe::set_store_cap(&root, CAP);

    // One repository at a time: nothing waits, so each search keeps all that
    // the reply can use.
    held_answers::take(&root);
    let expected = grep_with(1, &parent, DENSE);
    let one_by_one = held_answers::take(&root);
    assert_eq!(one_by_one.searches, CHILDREN);
    assert_eq!(one_by_one.most_rows, DENSE_ROWS);
    assert_eq!(expected["total_matches"], CHILDREN * DENSE_ROWS);
    assert_eq!(matched_files(&expected).len(), CAP);

    // All at once: the rows of the first, and no more waiting rows than the
    // reply keeps. Holding every answer would take 1,200.
    let together = grep_with(CHILDREN, &parent, DENSE);
    let held = held_answers::take(&root);
    assert_eq!(together, expected);
    assert!(
        (DENSE_ROWS..=DENSE_ROWS + CAP).contains(&held.most_rows),
        "{held:?}"
    );
    assert_eq!(held.searches, CHILDREN + (CHILDREN - 1), "{held:?}");

    // Answers that fit are searched once.
    let sparse = grep_with(CHILDREN, &parent, SPARSE);
    let held = held_answers::take(&root);
    assert_eq!(held.searches, CHILDREN, "{held:?}");
    assert!((5..=5 * CHILDREN).contains(&held.most_rows), "{held:?}");
    assert_eq!(sparse, grep_with(1, &parent, SPARSE));
    assert_eq!(matched_files(&sparse).len(), 5 * CHILDREN);

    // The same with few rows of many bytes.
    let expected = grep_with(1, &parent, WIDE);
    let of_one = held_answers::take(&root).most_bytes;
    assert!(of_one > 50 * 300, "{of_one}");
    assert_eq!(grep_with(CHILDREN, &parent, WIDE), expected);
    assert_eq!(held_answers::take(&root).searches, CHILDREN);
    held_answers::set_byte_limit(&root, of_one);
    assert_eq!(grep_with(CHILDREN, &parent, WIDE), expected);
    assert_eq!(
        held_answers::take(&root).searches,
        CHILDREN + (CHILDREN - 1)
    );
}
