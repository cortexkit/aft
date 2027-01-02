use super::wire;
use aft_base::folder_git::{Head, Reason, State};
use serde::Serialize;
use serde_json::json;

#[test]
fn folder_git_requests_require_a_bounded_absolute_folder() {
    let root = if cfg!(windows) { "C:/" } else { "/" };
    let valid = format!("{root}{}", "a".repeat(4096 - root.len()));
    assert!(wire::folder(&json!({"op":wire::READ,"folder":valid})).is_ok());
    for folder in [
        "".to_owned(),
        "relative/folder".to_owned(),
        format!("{root}{}", "é".repeat(2048)),
        format!("{root}bad\0path"),
    ] {
        assert_eq!(
            wire::folder(&json!({"op":wire::WATCH,"folder":folder}))
                .unwrap_err()
                .code,
            "invalid_request"
        );
    }
    assert!(wire::folder(&json!({"op":wire::READ})).is_err());
}

#[test]
fn folder_git_unreadable_reasons_have_stable_wire_names() {
    for (reason, name) in [
        (Reason::Missing, "missing"),
        (Reason::NotAFolder, "not_a_folder"),
        (Reason::NoAccess, "no_access"),
        (Reason::NetworkFolder, "network_folder"),
        (Reason::NotOpenedYet, "not_opened_yet"),
        (Reason::GitMissing, "git_missing"),
        (Reason::GitFailed, "git_failed"),
    ] {
        assert_eq!(
            serde_json::to_value(wire::Answer::from(&State::Unreadable(reason))).unwrap(),
            json!({"state":"unreadable","reason":name})
        );
    }
    assert_eq!(
        serde_json::to_value(wire::Answer::from(&State::NoRepository)).unwrap(),
        json!({"state":"no_repository"})
    );
}

#[test]
fn folder_git_serializers_match_the_committed_samples_byte_for_byte() {
    #[derive(Serialize)]
    struct Request {
        op: &'static str,
        folder: &'static str,
    }

    #[derive(Serialize)]
    struct Exchange<T> {
        request: Request,
        frames: T,
    }

    #[derive(Serialize)]
    struct SampleFrame<T> {
        kind: &'static str,
        body: T,
    }

    fn sample<T: Serialize>(op: &'static str, frames: T) -> String {
        let request = Request {
            op,
            folder: "/Users/example/project",
        };
        let mut bytes = serde_json::to_string_pretty(&Exchange { request, frames }).unwrap();
        bytes.push('\n');
        bytes
    }

    let detached = State::Repository {
        head: Head::Commit("1a2b3c4d5e6f".into()),
        usual_branch: Some("main".into()),
        changed_files: Some(0),
    };
    let first = State::Repository {
        head: Head::Branch("main".into()),
        usual_branch: Some("main".into()),
        changed_files: Some(0),
    };
    let later = State::Repository {
        head: Head::Branch("fix/login".into()),
        usual_branch: Some("main".into()),
        changed_files: Some(3),
    };
    assert_eq!(
        sample(
            wire::READ,
            [SampleFrame {
                kind: "response",
                body: wire::Response {
                    result: (&detached).into()
                }
            }]
        ),
        include_str!("../../../tests/fixtures/folder-git-v1/read.json")
    );
    assert_eq!(
        sample(
            wire::WATCH,
            [
                SampleFrame {
                    kind: "stream_data",
                    body: (&first).into()
                },
                SampleFrame {
                    kind: "stream_data",
                    body: wire::Answer::from(&later)
                }
            ]
        ),
        include_str!("../../../tests/fixtures/folder-git-v1/watch.json")
    );
}

#[cfg(target_os = "linux")]
mod real_bind;
