//! What a shell finds on disk when something went wrong there.

use super::super::live_owners::{for_root, forget_for_test, FILE_NAME};
use super::super::speech_policy_tests::Env;
use super::tests::*;
use super::*;

const KNOWN_FILE: &str = "gh-known-bots.json";

fn unread(computer: &Automatic, why: &str) {
    assert_eq!(refused(&comment_on(REPO)), unread_text(REPO), "{why}");
    let read = os(&["issue", "list", "--repo", REPO]);
    assert_eq!(run_command(&read), untouched(), "{why}");
    let _ = computer;
}

#[test]
fn a_shell_that_finds_no_record_refuses_writes() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[REPO]));
    fs::remove_file(computer.root().join(FILE_NAME)).unwrap();
    unread(&computer, "deleted");
    let write = os(&["issue", "comment", "7", "--body", "x"]);
    let nowhere = tempfile::tempdir().unwrap();
    assert_eq!(computer.route(&write, nowhere.path()), "refused");
    // What touches no repository still works.
    for args in [
        &["gist", "create", "x"][..],
        &["alias", "list"],
        &["auth", "login"],
    ] {
        assert_eq!(
            computer.route(&os(args), nowhere.path()),
            "plain",
            "{args:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn only_a_file_that_is_surely_missing_counts_as_missing() {
    use std::os::unix::fs::PermissionsExt as _;
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[REPO]));
    let mode = |mode| {
        fs::set_permissions(computer.root(), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o000);
    let readable = fs::read_dir(computer.root()).is_ok();
    forget_for_test(computer.root());
    let knows = for_root(computer.root()).knows_a_bot();
    mode(0o700);
    // The administrator can read any folder.
    assert!(readable || knows, "AFT must not forget its bots");
    assert!(known::Bots::read(computer.root()).has(REPO));
}

#[test]
fn a_damaged_second_file_doesnt_hide_what_it_held() {
    let _lock = crate::test_env::process_env_lock();
    for damage in ["{\"format_version\":1,\"gen", r#"{"format_version":9}"#] {
        let computer = Automatic::new();
        computer.answers(list(6, &[REPO]));
        computer.answers(list(5, &[OTHER_REPO]));
        unread(&computer, "intact");
        fs::write(computer.root().join(KNOWN_FILE), damage).unwrap();
        unread(&computer, damage);
        forget_for_test(computer.root());
        assert!(for_root(computer.root()).knows_a_bot());
        unread(&computer, "after a restart");
        computer.answers(list(7, &[OTHER_REPO]));
        assert_eq!(run_command(&comment_on(REPO)), untouched());
        assert!(!computer.root().join(KNOWN_FILE).exists());
    }
}

#[test]
fn the_list_stays_when_its_successor_cant_be_written() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[REPO]));
    // Nothing can replace a folder with content, as on a full disk.
    let blocked = computer.root().join(KNOWN_FILE);
    fs::create_dir_all(blocked.join("content")).unwrap();
    let owners = for_root(computer.root());
    owners.described(owners.describe_started(), false);
    fs::remove_dir_all(&blocked).unwrap();
    assert!(computer.root().join(FILE_NAME).exists());
    for restarted in [false, true] {
        if restarted {
            forget_for_test(computer.root());
        }
        assert!(for_root(computer.root()).knows_a_bot());
        refused(&comment_on(REPO));
    }
}

#[test]
fn a_second_aft_process_neither_deletes_nor_replaces_a_newer_list() {
    let _lock = crate::test_env::process_env_lock();
    for started_with in [None, Some(3)] {
        let computer = Automatic::new();
        if let Some(generation) = started_with {
            computer.answers(list(generation, &[]));
            forget_for_test(computer.root());
        }
        let second = for_root(computer.root());
        forget_for_test(computer.root());
        computer.answers(list(4, &[REPO]));
        let path = computer.root().join(FILE_NAME);
        let newest = fs::read(&path).unwrap();
        for _ in 0..2 {
            second.restore_file();
            assert_eq!(fs::read(&path).unwrap(), newest, "{started_with:?}");
        }
        assert!(second.knows_a_bot(), "it takes the news over");
        refused(&comment_on(REPO));
        // A newer list that it reads itself replaces the other one.
        second.described(second.describe_started(), true);
        second.list_read(second.read_started(), Ok(list(5, &[OTHER_REPO])));
        assert_eq!(run_command(&comment_on(REPO)), untouched());
        refused(&comment_on(OTHER_REPO));
    }
}

/// Service Connections was set up anew while a file with a higher number was
/// left by another process that is gone.
#[test]
fn a_newer_list_of_another_process_goes_after_it_was_confirmed_as_gone() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[]));
    let owners = for_root(computer.root());
    let path = computer.root().join(FILE_NAME);
    let theirs =
        r#"{"format_version":1,"generation":7,"repositories":{"example/project":"agent-one"}}"#;
    fs::write(&path, theirs).unwrap();
    owners.restore_file();
    let now = std::time::Instant::now();
    owners.answered_at(&std::sync::Arc::new(list(3, &[])), now);
    owners.restore_file();
    refused(&comment_on(REPO));
    let later = now + Duration::from_secs(61);
    owners.answered_at(&std::sync::Arc::new(list(3, &[])), later);
    owners.restore_file();
    assert_eq!(run_command(&comment_on(REPO)), untouched());
}

#[test]
fn the_shell_reads_the_folder_of_the_aft_that_marked_it() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[REPO]));
    let elsewhere = tempfile::tempdir().unwrap();
    let _explicit = Env::set("AFT_GH_SHIM_STATE_DIR", None);
    let _own = Env::set("XDG_STATE_HOME", Some(elsewhere.path().as_os_str()));
    refused(&comment_on(OTHER_REPO));
    let _marked = Env::set(STATE_DIR_ENV, Some(computer.root().as_os_str()));
    assert_eq!(StatePaths::process_root(), computer.root());
    refused(&comment_on(REPO));
    assert_eq!(run_command(&comment_on(OTHER_REPO)), untouched());
    let _by_setting = Env::set(AUTOMATIC_ENV, None);
    assert_ne!(StatePaths::process_root(), computer.root());
}

/// Each process starts from the files as they are.
fn process(root: &Path) -> std::sync::Arc<super::super::live_owners::LiveOwners> {
    forget_for_test(root);
    let owners = for_root(root);
    forget_for_test(root);
    owners.described(owners.describe_started(), true);
    owners
}

fn reads(owners: &super::super::live_owners::LiveOwners, generation: u64, bots: &[&str]) {
    owners.list_read(owners.read_started(), Ok(list(generation, bots)));
}

/// Giving a permission back doesn't always move the number.
#[test]
fn two_lists_with_one_number_count_together_until_one_is_read_again() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    let has = |repository: &str| known::Bots::read(root).has(repository);
    let (one, two) = (process(root), process(root));
    reads(&one, 5, &[]);
    reads(&two, 5, &[REPO]);
    for _ in 0..2 {
        one.restore_file();
        assert!(has(REPO), "the first process must not forget it");
        assert!(process(root).knows_a_bot(), "nor a restart");
        two.restore_file();
        assert!(has(REPO));
    }
    // The next list that either one reads replaces both, and both agree on it.
    for (reader, other, bots) in [(&one, &two, &[REPO][..]), (&two, &one, &[])] {
        reads(reader, 5, bots);
        assert_eq!(has(REPO), !bots.is_empty());
        other.restore_file();
        reads(other, 5, bots);
        reader.restore_file();
        assert_eq!(has(REPO), !bots.is_empty(), "both read the same");
        assert!(!root.join(KNOWN_FILE).exists());
    }
}

#[test]
fn a_bot_survives_two_processes_that_write_at_the_same_moment() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    for round in 0..60 {
        for name in [FILE_NAME, KNOWN_FILE] {
            let _ = fs::remove_file(root.join(name));
        }
        let (one, two) = (process(root), process(root));
        reads(&one, 3, &[]);
        reads(&two, 3, &[]);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (owners, generation, bots) in [(&one, 5, &[REPO][..]), (&two, 4, &[])] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    reads(owners, generation, bots);
                });
            }
        });
        assert!(known::Bots::read(root).has(REPO), "round {round}");
    }
}

/// A permission is given back, and only one of two processes knows it yet.
#[test]
fn a_bot_that_can_be_used_again_is_not_refused_for_good() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    let answer = |usable: bool| {
        let row = json!([{"repository":REPO,"agent_id":"agent-one","app_handle_id":"app","reason":"no_permission"}]);
        let (bindings, unusable) = if usable {
            (row, json!([]))
        } else {
            (json!([]), row)
        };
        let reply = json!({"result":{"generation":5,"bindings":bindings,"unusable":unusable}});
        super::super::live_owners::OwnerList::from_reply(&reply).unwrap()
    };
    let reads = |owners: &super::super::live_owners::LiveOwners, usable| {
        owners.list_read(owners.read_started(), Ok(answer(usable)));
    };
    let refused = || known::Bots::read(root).unusable(REPO).is_some();
    let (one, two) = (process(root), process(root));
    reads(&one, false);
    reads(&two, false);
    assert!(refused());
    reads(&one, true);
    assert!(!refused(), "the answer that just came counts");
    two.restore_file();
    assert!(known::Bots::read(root).has(REPO));
    assert!(
        two.describe_first(std::time::Instant::now()),
        "it asks again"
    );
    reads(&two, true);
    one.restore_file();
    assert!(!refused());
    assert!(!root.join(KNOWN_FILE).exists(), "both agree again");
}
