use std::cell::RefCell;

use super::super::live_owners::OwnerList;
use super::*;

const FORMER: &str = "example/former";
const BOTS: &str = "example/project";
const NOT_FOUND: &str = "gh api repos/x/y failed (exit status: 1): gh: Not Found (HTTP 404)";

thread_local! {
    static GITHUB: RefCell<BTreeMap<String, Result<String, String>>> = RefCell::default();
    static ASKED: RefCell<Vec<String>> = RefCell::default();
}

/// Stands in for the question to GitHub. A name that no test gave an answer for
/// is still the repository's own.
pub(super) fn question(repository: &str) -> Option<Result<String, String>> {
    ASKED.with_borrow_mut(|asked| asked.push(repository.to_string()));
    let answer = GITHUB.with_borrow(|answers| answers.get(repository).cloned());
    Some(answer.unwrap_or_else(|| Ok(repository.to_string())))
}

/// What GitHub answers on this thread until this is dropped.
pub(in crate::gh_shim) struct GitHub;

impl GitHub {
    pub(in crate::gh_shim) fn answers(answers: &[(&str, Result<&str, &str>)]) -> Self {
        let own = |(name, answer): &(&str, Result<&str, &str>)| {
            let answer = answer.map(str::to_string).map_err(str::to_string);
            (name.to_string(), answer)
        };
        GITHUB.set(answers.iter().map(own).collect());
        ASKED.take();
        Self
    }

    /// The names it was asked about since the last call.
    pub(in crate::gh_shim) fn asked(&self) -> Vec<String> {
        ASKED.take()
    }
}

impl Drop for GitHub {
    fn drop(&mut self) {
        GITHUB.take();
        ASKED.take();
    }
}

fn bots(repositories: &[&str]) -> Bots {
    let rows: Vec<_> = repositories
        .iter()
        .map(|name| json!({"repository":name,"agent_id":"agent-one","app_handle_id":"app"}))
        .collect();
    let reply = json!({"result":{"generation":1,"bindings":rows}});
    Bots::of_list(&std::sync::Arc::new(OwnerList::from_reply(&reply).unwrap()))
}

fn name(name: &str) -> Today {
    Today::Name(name.into())
}

/// Make the remembered answer older by so many seconds.
fn age(root: &Path, seconds: u64) {
    let path = root.join(FILE_NAME);
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let asked = &mut record["names"][FORMER]["asked_unix_secs"];
    *asked = json!(asked.as_u64().unwrap() - seconds);
    fs::write(path, record.to_string()).unwrap();
}

#[test]
fn an_answer_is_remembered_for_less_than_a_day() {
    let dir = tempfile::tempdir().unwrap();
    let ask = || today(dir.path(), FORMER, &bots(&[BOTS]));
    let github = GitHub::answers(&[(FORMER, Ok("Example/Project\n"))]);
    for _ in 0..3 {
        assert_eq!(ask(), name(BOTS));
    }
    assert_eq!(github.asked(), [FORMER], "one question");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let file = fs::metadata(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }

    // A new repository took the name.
    let github = GitHub::answers(&[]);
    age(dir.path(), HOLDS_FOR_SECS - 60);
    assert_eq!(ask(), name(BOTS));
    assert_eq!(github.asked(), [""; 0]);
    age(dir.path(), 60);
    assert_eq!(ask(), name(FORMER), "a day is over");
    assert_eq!(github.asked(), [FORMER]);
    assert_eq!(ask(), name(FORMER));
    assert_eq!(
        github.asked(),
        [""; 0],
        "that nothing changed is remembered"
    );
}

#[test]
fn an_answer_without_a_bot_counts_only_for_the_same_list_of_bots() {
    let dir = tempfile::tempdir().unwrap();
    let github = GitHub::answers(&[(FORMER, Ok("example/second"))]);
    let ask = |repositories: &[&str]| today(dir.path(), FORMER, &bots(repositories));
    assert_eq!(ask(&["example/other"]), name("example/second"));
    assert_eq!(ask(&["example/other"]), name("example/second"));
    assert_eq!(github.asked(), [FORMER]);
    // The repository was renamed once more, and its bot is listed under the
    // third name.
    let github = GitHub::answers(&[(FORMER, Ok(BOTS))]);
    assert_eq!(ask(&["example/other", BOTS]), name(BOTS));
    assert_eq!(github.asked(), [FORMER]);
}

#[test]
fn a_failed_question_is_unknown_and_not_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let ask = |repositories: &[&str]| today(dir.path(), FORMER, &bots(repositories));
    for error in [
        "error connecting to api.github.com",
        "gh: API rate limit exceeded (HTTP 403)",
        "gh: Bad credentials (HTTP 401)",
        "15 s rename check deadline exceeded",
    ] {
        let _github = GitHub::answers(&[(FORMER, Err(error))]);
        assert_eq!(ask(&[BOTS]), Today::Unknown, "{error}");
    }
    for answer in ["", "null", "a/b/c", "https://github.com/example/project"] {
        let _github = GitHub::answers(&[(FORMER, Ok(answer))]);
        assert_eq!(ask(&[BOTS]), Today::Unknown, "{answer}");
    }
    assert!(!dir.path().join(FILE_NAME).exists());

    // The repository is gone, and with it what was remembered.
    let github = GitHub::answers(&[]);
    assert_eq!(ask(&[BOTS]), name(FORMER));
    drop(github);
    let _github = GitHub::answers(&[(FORMER, Err(NOT_FOUND))]);
    assert_eq!(ask(&["example/other"]), Today::NotFound);
    assert!(Record::read(dir.path()).names.is_empty());
}

#[test]
fn a_file_that_makes_no_sense_is_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let github = GitHub::answers(&[(FORMER, Ok(BOTS))]);
    let known = bots(&[BOTS]).fingerprint();
    let entry = |today: &str, asked: u64| {
        json!({"format_version":1,"names":{FORMER:
            {"today":today,"asked_unix_secs":asked,"bots":known}}})
        .to_string()
    };
    let now = unix_seconds();
    for content in [
        String::new(),
        "{".into(),
        entry("Example/Project", now),
        entry("--repo", now),
        entry("example/other", now + 3_600),
        entry("example/other", now).replace("\"format_version\":1", "\"format_version\":2"),
    ] {
        fs::write(dir.path().join(FILE_NAME), &content).unwrap();
        assert_eq!(today(dir.path(), FORMER, &bots(&[BOTS])), name(BOTS));
        assert_eq!(github.asked(), [FORMER], "{content}");
    }
}
