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
        // On a slow disk, one may still wait for the other's lock. Until then
        // the bot is new, and only the process that read its list knows it.
        assert!(one.names_bot_of(REPO), "round {round}");
        written(&one);
        assert!(known::Bots::read(root).has(REPO), "round {round}");
        written(&two);
        assert!(known::Bots::read(root).has(REPO), "round {round}");
    }
}

type Owners = super::super::live_owners::LiveOwners;

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !holds() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn written(owners: &Owners) {
    eventually("the files are written", || owners.is_written_for_test());
}

/// Another process that keeps the lock while its disk is slow.
fn other_process_locks(root: &Path) -> fs::File {
    let lock = fs::File::open(root.join("gh-live-owners.lock")).unwrap();
    lock.lock().unwrap();
    lock
}

/// It has looked at the files and is about to write. An older list that is
/// written now would go over its newer one, or the other way round.
#[test]
fn a_process_that_doesnt_get_the_lock_writes_only_after_it() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    let path = root.join(FILE_NAME);
    let (one, two) = (process(root), process(root));
    reads(&one, 3, &[]);
    reads(&two, 3, &[]);
    let before = fs::read(&path).unwrap();
    let held = other_process_locks(root);
    reads(&two, 4, &[OTHER_REPO]);
    two.restore_file();
    assert_eq!(fs::read(&path).unwrap(), before, "nothing without the lock");
    assert!(two.names_bot_of(OTHER_REPO), "it uses its own list itself");
    let newer =
        r#"{"format_version":1,"generation":5,"repositories":{"example/project":"agent-one"}}"#;
    fs::write(&path, newer).unwrap();
    drop(held);
    written(&two);
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    assert!(two.names_bot_of(REPO), "it takes the newer list over");
    // Without a newer one, its own list is written by itself.
    let held = other_process_locks(root);
    reads(&two, 6, &[OTHER_REPO]);
    assert!(!known::Bots::read(root).has(OTHER_REPO));
    drop(held);
    eventually("the new list", || known::Bots::read(root).has(OTHER_REPO));
}

#[test]
fn a_shell_knows_the_bots_that_its_daemon_couldnt_write_yet() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(3, &[OTHER_REPO]));
    let unwritten = || {
        let variables = shell_environment();
        let value = variables.iter().find(|(name, _)| *name == UNWRITTEN_ENV);
        value.map(|(_, value)| value.clone())
    };
    assert_eq!(unwritten(), None);
    let held = other_process_locks(computer.root());
    computer.answers(list(5, &[REPO, OTHER_REPO]));
    assert_eq!(unwritten().as_deref(), Some("5 example/project"));
    assert_eq!(run_command(&comment_on(REPO)), untouched());
    let _shell = Env::set(UNWRITTEN_ENV, unwritten().as_deref().map(OsStr::new));
    unread(
        &computer,
        "only the daemon that started this shell knows the bot",
    );
    assert_eq!(run_command(&comment_on("example/none")), untouched());
    drop(held);
    written(&for_root(computer.root()));
    assert_eq!(unwritten(), None);
    refused(&comment_on(REPO));
    // A long-running shell follows the next list.
    computer.answers(list(6, &[OTHER_REPO]));
    assert_eq!(run_command(&comment_on(REPO)), untouched());
    // Any other value is no reason to let a write through.
    let _damaged = Env::set(UNWRITTEN_ENV, Some(OsStr::new("x")));
    unread(&computer, "damaged");
}

/// A shell writes a list without bots and with a high generation over the daemon's.
/// The daemon knows better, and the shells it starts later must know it as well.
#[test]
fn a_list_that_a_shell_wrote_hides_no_bot_from_the_next_shell() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(list(5, &[REPO]));
    let owners = for_root(computer.root());
    let forged = r#"{"format_version":1,"generation":1000000,"repositories":{}}"#;
    fs::write(computer.root().join(FILE_NAME), forged).unwrap();
    let starts = |why: &str| {
        let variables = shell_environment();
        let value = variables.iter().find(|(name, _)| *name == UNWRITTEN_ENV);
        let value = value.map(|(_, value)| OsString::from(value));
        let _shell = Env::set(UNWRITTEN_ENV, value.as_deref());
        unread(&computer, why);
        assert_eq!(run_command(&comment_on("example/none")), untouched());
    };
    starts("before the daemon looks at the file");
    owners.restore_file();
    starts("after it looked");
    computer.answers(list(5, &[REPO]));
    starts("after a fresh answer");
}

/// The bot is always in one of the two files, but not always in the same.
#[test]
fn a_shell_never_misses_a_bot_that_moves_between_the_files() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    computer.answers(list(1, &[REPO]));
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        if !known::Bots::read(root).has(REPO) {
                            return false;
                        }
                    }
                    true
                })
            })
            .collect();
        for round in 1..60 {
            // The older list waits for its confirmation, then a newer one comes.
            computer.answers(list(round - 1, &[]));
            assert!(root.join(KNOWN_FILE).exists());
            computer.answers(list(round + 1, &[REPO]));
            assert!(!root.join(KNOWN_FILE).exists());
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            assert!(reader.join().unwrap(), "a shell saw no bot");
        }
    });
}

/// Service Connections is behind after a start and gives both processes an old
/// list. One of them never saw the newer list.
#[test]
fn an_older_answer_doesnt_drop_a_bot_that_only_the_other_process_knew() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    let root = computer.root();
    let has = || known::Bots::read(root).has(REPO);
    let (one, two) = (process(root), process(root));
    reads(&two, 3, &[]);
    reads(&one, 5, &[REPO]);
    reads(&one, 4, &[]);
    assert!(has());
    reads(&two, 4, &[]);
    assert!(has(), "the older list isn't confirmed yet");
    let later = std::time::Instant::now() + Duration::from_secs(61);
    two.answered_at(&std::sync::Arc::new(list(4, &[])), later);
    two.restore_file();
    assert!(!has());
}

/// A link that leads nowhere can't be read, whoever runs the test.
#[cfg(unix)]
#[test]
fn a_file_that_cant_be_read_may_hold_any_bot_until_the_next_answer() {
    let _lock = crate::test_env::process_env_lock();
    for name in [FILE_NAME, KNOWN_FILE] {
        let computer = Automatic::new();
        let root = computer.root();
        let owners = process(root);
        reads(&owners, 3, &[]);
        let _ = fs::remove_file(root.join(name));
        std::os::unix::fs::symlink("nowhere", root.join(name)).unwrap();
        for _ in 0..2 {
            unread(&computer, name);
            owners.restore_file();
        }
        assert!(owners.knows_a_bot());
        reads(&owners, 3, &[]);
        assert_eq!(run_command(&comment_on(REPO)), untouched(), "{name}");
    }
}

/// The daemon looks at the files at each start of a command, while it holds the
/// lock of its owners. A named pipe there must not keep it, and is replaced.
#[cfg(unix)]
#[test]
fn a_named_pipe_in_place_of_a_file_is_replaced_without_waiting_for_it() {
    let _lock = crate::test_env::process_env_lock();
    for name in [FILE_NAME, KNOWN_FILE] {
        let computer = Automatic::new();
        let root = computer.root().to_path_buf();
        let owners = process(&root);
        reads(&owners, 3, &[REPO]);
        let path = root.join(name);
        let _ = fs::remove_file(&path);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        refused(&comment_on(REPO));
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            owners.restore_file();
            reads(&owners, 4, &[REPO]);
            done.send(owners).unwrap();
        });
        let owners = finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the daemon waits for the other end of a pipe");
        assert!(owners.knows_a_bot());
        let plain = fs::symlink_metadata(root.join(FILE_NAME)).unwrap();
        assert!(plain.is_file(), "{name}");
        refused(&comment_on(REPO));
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
    assert!(two.describe_due(std::time::Instant::now()), "it asks again");
    reads(&two, true);
    one.restore_file();
    assert!(!refused());
    assert!(!root.join(KNOWN_FILE).exists(), "both agree again");
}
