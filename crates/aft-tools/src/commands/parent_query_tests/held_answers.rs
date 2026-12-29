//! What a parent folder's grep holds in memory while the answers of its
//! repositories wait for each other.

use super::*;
use crate::executor::{install_job_cancellation, JobCancellation};
use crate::parent_search::query::held_answers_for_test as held_answers;

const CHILDREN: usize = 4;
/// Rows a reply may keep, instead of the 100,000 of a real one.
const CAP: usize = 400;
const DENSE: &str = "HELD_ANSWERS_DENSE_TOKEN";
const DENSE_ROWS: usize = 300;
const SPARSE: &str = "HELD_ANSWERS_SPARSE_TOKEN";
const SKEWED: &str = "HELD_ANSWERS_SKEWED_TOKEN";
const WIDE: &str = "HELD_ANSWERS_WIDE_TOKEN";

/// The reply when `threads` repositories are searched at once.
fn grep_with(threads: usize, ctx: &AppContext, pattern: &str) -> Value {
    cancellable_grep_with(threads, ctx, pattern, JobCancellation::new())
}

/// [`grep_with`] for a call that `job` can cancel.
fn cancellable_grep_with(
    threads: usize,
    ctx: &AppContext,
    pattern: &str,
    job: JobCancellation,
) -> Value {
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|index| format!("aft-rayon-held-answers-{index}"))
        .num_threads(threads)
        .build()
        .unwrap();
    let mut reply = pool.install(|| {
        let _job = install_job_cancellation(job);
        grep(ctx, pattern)
    });
    reply["search_ms"] = Value::Null;
    reply
}

/// A folder of [`CHILDREN`] indexed repositories, whose greps keep [`CAP`] rows.
fn searched_folder(temp: &tempfile::TempDir) -> (PathBuf, Arc<AppContext>) {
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
        if index == 1 {
            write(
                &child,
                "skewed.txt",
                &format!("{SKEWED}\n").repeat(DENSE_ROWS),
            );
        }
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
    (root, parent)
}

#[test]
fn a_finished_parent_grep_replay_replaces_rows_from_the_first_search() {
    let temp = tempfile::tempdir().unwrap();
    let (root, parent) = searched_folder(&temp);
    // A low byte limit for waiting answers makes the child replay its search.
    held_answers::set_byte_limit(&root, 3072);
    held_answers::take(&root);
    let file = root.join("child-1/skewed.txt");
    let replacement = temp.path().join("incoming");
    std::fs::write(
        &replacement,
        format!("{}{SKEWED}\n", "other\n".repeat(DENSE_ROWS)),
    )
    .unwrap();
    held_answers::before_second_searches(&root, move || {
        std::fs::rename(replacement, file).unwrap();
    });
    let reply = grep_with(CHILDREN, &parent, SKEWED);
    assert_eq!(held_answers::take(&root).searches, CHILDREN + 1);
    assert_eq!(reply["complete"], true, "{reply}");
    assert_eq!(reply["total_matches"], 1, "{reply}");
    let matches = reply["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{reply}");
    assert_eq!(matches[0]["line"], DENSE_ROWS + 1);
}

#[test]
fn a_parent_grep_holds_few_rows_of_the_repositories_that_wait_their_turn() {
    let temp = tempfile::tempdir().unwrap();
    let (root, parent) = searched_folder(&temp);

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

/// The second searches share the time limit of the first ones, and the call
/// can cancel both.
#[test]
fn a_parent_grep_out_of_time_or_cancelled_searches_no_repository_again() {
    let temp = tempfile::tempdir().unwrap();
    let (root, parent) = searched_folder(&temp);
    held_answers::take(&root);

    let budget = Duration::from_secs(3);
    held_answers::set_scan_budget(&root, budget);
    held_answers::before_second_searches(&root, move || std::thread::sleep(budget));
    let reply = grep_with(CHILDREN, &parent, DENSE);
    assert_eq!(held_answers::take(&root).searches, CHILDREN);
    // The rows that waited are kept, and the reply says that it stopped early.
    let files = matched_files(&reply);
    assert_eq!(files.len(), CAP);
    assert!(files.iter().any(|file| !file.contains("child-0")));
    assert_eq!(reply["scan_deadline_reached"], true);
    assert_eq!(reply["complete"], false);

    held_answers::set_scan_budget(&root, DEADLINE);
    let job = JobCancellation::new();
    let cancel = job.clone();
    held_answers::before_second_searches(&root, move || cancel.request_cancel());
    cancellable_grep_with(CHILDREN, &parent, DENSE, job.clone());
    assert_eq!(held_answers::take(&root).searches, CHILDREN);

    // The searches that run side by side know of the cancellation too.
    cancellable_grep_with(CHILDREN, &parent, DENSE, job);
    assert_eq!(held_answers::take(&root).most_rows, 0);
}

#[test]
fn a_parent_grep_keeps_the_waiting_childs_rows_without_replay() {
    let temp = tempfile::tempdir().unwrap();
    let (root, parent) = searched_folder(&temp);
    held_answers::take(&root);
    let budget = Duration::from_secs(3);
    held_answers::set_scan_budget(&root, budget);
    // Both children have finished; the later groups cannot start. The first
    // group's matching child must already have kept all the rows in the reply.
    held_answers::before_second_searches(&root, move || std::thread::sleep(budget));
    let answer = grep_with(2, &parent, SKEWED);
    assert_eq!(matched_files(&answer).len(), DENSE_ROWS);
    assert_eq!(held_answers::take(&root).searches, 2);
    assert_eq!(answer["scan_deadline_reached"], true);
}

#[test]
fn a_parent_grep_does_not_give_a_loading_child_a_fresh_deadline() {
    with_loading_child(|parent, root, _| {
        held_answers::set_scan_budget(root, Duration::ZERO);
        let answer = grep(parent, COMMON);
        assert!(matched_files(&answer).is_empty(), "{answer:#}");
        assert_eq!(answer["scan_deadline_reached"], true);
        assert_eq!(answer["complete"], false);
    });
}
