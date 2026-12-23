//! Bots that AFT may not use, with the replies that Service Connections sends.

use sha2::{Digest as _, Sha256};

use super::super::live_owners::{for_root, forget_for_test, Observed, OwnerList, FILE_NAME};
use super::super::speech_policy_tests::Env;
use super::tests::*;
use super::*;

const KNOWN_FILE: &str = "gh-known-bots.json";
const REMOVED: &str = "This repository's GitHub bot can't be used: AFT's permission for it was removed with `ck plexus-admin revoke-grant`. `ck plexus-admin handle-grant` gives it back. Nothing was sent.";
const OTHER_REASON: &str =
    "This repository's GitHub bot can't be used right now. Nothing was sent.";

macro_rules! samples {
    ($($name:literal),*) => {
        [$(($name, include_str!(concat!("../../fixtures/gh_shim/github-bindings-unusable-v1-pretag/", $name)))),*]
    };
}
const SUMS: &str =
    include_str!("../../fixtures/gh_shim/github-bindings-unusable-v1-pretag/SHA256SUMS");
const SAMPLES: [(&str, &str); 7] = samples!(
    "agent-after.reply.json",
    "agent-before.reply.json",
    "list-after.reply.json",
    "list-before.reply.json",
    "other-agent-after.reply.json",
    "synthetic-both-lists.reply.json",
    "synthetic-unknown-reason.reply.json"
);

fn sample(name: &str) -> OwnerList {
    let (_, text) = SAMPLES.iter().find(|(own, _)| *own == name).unwrap();
    OwnerList::from_reply(&serde_json::from_str(text).unwrap()).unwrap()
}

fn refusal(text: &str) -> String {
    format!("gh-shim: gh_shim_unbound_target: {text}")
}

#[test]
fn the_samples_are_the_bytes_that_service_connections_recorded() {
    assert_eq!(SUMS.lines().count(), SAMPLES.len());
    for (name, text) in SAMPLES {
        let line = format!("{:x}  {name}", Sha256::digest(text));
        assert!(SUMS.lines().any(|own| own == line), "{line}");
    }
}

#[test]
fn a_bot_that_cant_be_used_is_no_missing_bot() {
    let _lock = crate::test_env::process_env_lock();
    for (name, unusable, text) in [
        ("list-after.reply.json", &["o/a", "o/z"][..], REMOVED),
        ("synthetic-both-lists.reply.json", &["o/x"], REMOVED),
        (
            "synthetic-unknown-reason.reply.json",
            &["o/a"],
            OTHER_REASON,
        ),
    ] {
        let computer = Automatic::new();
        computer.answers(sample("list-before.reply.json"));
        for repository in unusable {
            assert_eq!(
                computer.route(&comment_on(repository), Path::new("/")),
                "governed"
            );
        }
        computer.answers(sample(name));
        for restarted in [false, true] {
            if restarted {
                computer.restart();
            }
            assert!(for_root(computer.root()).knows_a_bot());
            for repository in unusable {
                for bypass in [None, Some(OsStr::new("operator"))] {
                    let _bypass = Env::set("GH_SHIM_BYPASS", bypass);
                    let merge = os(&["pr", "merge", "7", "--squash", "-R", repository]);
                    assert_eq!(refused(&comment_on(repository)), refusal(text), "{name}");
                    assert_eq!(refused(&merge), refusal(text), "{name}");
                }
                let read = os(&["issue", "list", "-R", repository]);
                assert_eq!(run_command(&read), untouched());
            }
            assert_eq!(run_command(&comment_on("o/free")), untouched());
        }
    }
}

/// The same with `github.shim: true`. There, the operator bypass would otherwise
/// run a write with the login of the person at this computer.
#[test]
fn an_explicit_setting_refuses_such_a_write_too() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(sample("list-after.reply.json"));
    let _on = Env::set(
        crate::gh_shim_paths::GH_SHIM_ENABLED_ENV,
        Some(OsStr::new("1")),
    );
    let _bypass = Env::set("GH_SHIM_BYPASS", Some(OsStr::new("operator")));
    for command in [
        comment_on("o/a"),
        os(&["pr", "merge", "7", "--squash", "-R", "O/Z"]),
        os(&["cache", "delete", "7", "-R", "o/a"]),
        os(&["variable", "set", "K", "-b", "v", "-R", "o/a"]),
        os(&["api", "-X", "PUT", "repos/o/a/pulls/7/merge"]),
    ] {
        assert_eq!(refused(&command), refusal(REMOVED), "{command:?}");
    }
    assert_eq!(
        run_command(&os(&["issue", "list", "-R", "o/a"])),
        untouched()
    );
}

/// Each file must keep it: the list in force, and the one for what is known
/// beyond that.
#[test]
fn both_files_keep_a_bot_that_cant_be_used() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(sample("list-after.reply.json"));
    let owners = for_root(computer.root());
    owners.described(owners.describe_started(), false);
    assert!(!computer.root().join(FILE_NAME).exists());
    assert!(computer.root().join(KNOWN_FILE).exists());
    forget_for_test(computer.root());
    for repository in ["o/a", "o/x"] {
        let expected = unread_text(repository);
        assert_eq!(
            refused(&comment_on(repository)),
            expected,
            "the list is gone"
        );
    }
    // An older Service Connections sends no `unusable` rows. Its list says that
    // there is no such bot.
    computer.answers(list(10, &["o/x"]));
    assert_eq!(run_command(&comment_on("o/a")), untouched());
}

/// An older AFT reads `repositories` and doesn't know the other field. It finds
/// the repository there, so it never takes it for one without a bot.
#[test]
fn an_older_aft_finds_the_repository_in_the_file() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(sample("list-after.reply.json"));
    let path = computer.root().join(FILE_NAME);
    let mut file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        file,
        json!({
            "format_version": 1,
            "generation": 8,
            "repositories": {"o/a": "agent-y", "o/x": "agent-x", "o/z": "agent-y"},
            "unusable": {"o/a": "no_permission", "o/z": "no_permission"},
        })
    );
    file.as_object_mut().unwrap().remove("unusable");
    fs::write(&path, file.to_string()).unwrap();
    assert_eq!(
        computer.route(&comment_on("o/a"), Path::new("/")),
        "governed"
    );
}

/// Taking a permission away and giving it back leaves the number as it is. Only
/// the rows of the agent's next command show it.
#[test]
fn a_permission_that_changes_is_noticed_under_the_same_number() {
    let _lock = crate::test_env::process_env_lock();
    let computer = Automatic::new();
    computer.answers(sample("list-before.reply.json"));
    let owners = for_root(computer.root());
    let read = |name: &str, agent: &str| {
        let (_, text) = SAMPLES.iter().find(|(own, _)| *own == name).unwrap();
        Observed::from_reply(&serde_json::from_str(text).unwrap(), agent).unwrap()
    };
    let route = |repository: &str| computer.route(&comment_on(repository), Path::new("/"));
    let before = read("agent-before.reply.json", "agent-y");
    let after = read("agent-after.reply.json", "agent-y");
    let other = read("other-agent-after.reply.json", "agent-x");
    for _ in 0..2 {
        assert!(!owners.needs_list(&before));
        assert!(!owners.needs_list(&other));
        assert!(owners.needs_list(&after), "the permission is gone");
        computer.answers(sample("list-after.reply.json"));
        assert!(!owners.needs_list(&after));
        assert!(!owners.needs_list(&other));
        assert_eq!(route("o/a"), "refused");
        assert!(owners.needs_list(&before), "the permission is back");
        computer.answers(sample("list-before.reply.json"));
        assert_eq!(route("o/a"), "governed");
    }
}
