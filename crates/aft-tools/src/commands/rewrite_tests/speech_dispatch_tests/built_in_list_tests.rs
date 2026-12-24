//! Bot writes under the list of commands that comes with AFT: from a shell's
//! start, through a change of the AFT version or of who decides, to the send.

use super::*;
use aft_engine::gh_shim::command_list::OtherVersionForTest;

const REPO: &str = "live/only";
const AGENT: &str = "agent-live";

fn owners(rows: &[(&str, &str)]) -> Value {
    let repositories: HashMap<_, _> = rows.iter().copied().collect();
    json!({"format_version":1,"generation":4,"repositories":repositories})
}

fn offered() -> Value {
    json!({"capabilities":["plexus:github.bindings-authority/v1"]})
}

/// Start a command for the bot of [`REPO`]. `live` makes Service Connections
/// (and with it the built-in list) decide from the start.
fn options(live: bool) -> LaunchOptions {
    LaunchOptions {
        repository: Some(REPO.into()),
        agent: Some(AGENT.into()),
        undecided: !live,
        owner_file: live.then(|| owners(&[(REPO, AGENT)])),
        ..Default::default()
    }
}

/// Change who decides, as the daemon learns it at any moment.
fn decide(root: &Path, live: bool) {
    let owners = owners(&[(REPO, AGENT)]);
    aft_engine::gh_shim::live_owners::decide_for_test(root, live.then_some(&owners));
}

fn state_root(fixture: &Fixture) -> PathBuf {
    fixture._dir.path().join("shim")
}

fn sends(fixture: &Fixture) -> usize {
    fixture.plex.state.lock().unwrap().sends
}

/// The rows of the ledger of signed lists. This AFT writes none, but an older one
/// reads the ledger, and it only lets numbers rise.
fn ledger(fixture: &Fixture) -> Vec<(String, String)> {
    let conn = fixture.service.store.test_connect().unwrap();
    let mut rows = Vec::new();
    for table in ["gh_speech_policy_versions", "gh_speech_policy_watermarks"] {
        let mut query = conn
            .prepare(&format!("SELECT artifact_id,version FROM {table}"))
            .unwrap();
        let found = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        rows.extend(found.map(Result::unwrap));
    }
    rows
}

/// Send a write. A busy computer can miss the short limit of a check before the
/// send; then nothing was sent, and the write is tried again as the refusal says.
async fn post(fixture: &Fixture, nonce: &str) -> RelayReply {
    let before = sends(fixture);
    let mut tries = 0;
    loop {
        let answer = fixture.post(false, &format!("{nonce}-{tries}")).await;
        tries += 1;
        if answer.data["reason"] != "timeout" || tries == 10 {
            return answer;
        }
        assert_eq!(sends(fixture), before, "{nonce}");
    }
}

async fn posts(fixture: &Fixture, nonce: &str) {
    let before = sends(fixture);
    let answer = post(fixture, nonce).await;
    assert!(answer.ok, "{nonce}: {:?}", answer.data);
    assert_eq!(sends(fixture), before + 1, "{nonce}");
}

async fn refuses(fixture: &Fixture, nonce: &str, reason: &str) {
    let before = sends(fixture);
    let answer = post(fixture, nonce).await;
    assert_eq!(
        (&answer.data["refusal_code"], &answer.data["reason"]),
        (&json!("task_gh_policy_denied"), &json!(reason)),
        "{nonce}"
    );
    assert_eq!(sends(fixture), before, "{nonce}");
}

#[tokio::test]
async fn an_empty_computer_learns_at_its_first_shell_start_who_decides() {
    let _lock = crate::test_env::process_env_lock();
    for switched_on in [true, false] {
        let worker = switched_on.then(aft_engine::gh_shim::switched_on::switch_on_for_test);
        let mut options = options(false);
        options.sdk_daemon = true;
        options.foreground = true;
        options.description = Some(offered());
        let fixture = Fixture::new_with_options(false, options).await;
        let asked = fixture
            .sdk
            .as_ref()
            .unwrap()
            .requests()
            .iter()
            .filter(|body| body["name"] == "role.describe")
            .count();
        assert_eq!(asked, usize::from(switched_on));
        let answer = fixture.post(true, "first").await;
        assert_eq!(answer.ok, switched_on, "{:?}", answer.data);
        assert_eq!(sends(&fixture), usize::from(switched_on));
        assert!(ledger(&fixture).is_empty());
        drop(worker);
    }
}

#[tokio::test]
async fn a_running_command_survives_an_update_the_way_back_and_the_update_again() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, options(true)).await;
    posts(&fixture, "before").await;
    for turn in ["update", "update-again"] {
        {
            let _updated = OtherVersionForTest::with("release create", None);
            posts(&fixture, turn).await;
            let stricter = OtherVersionForTest::with("issue comment", Some("admin"));
            refuses(
                &fixture,
                &format!("{turn}-stricter"),
                "classification_changed",
            )
            .await;
            drop(stricter);
        }
        posts(&fixture, &format!("back-after-{turn}")).await;
    }
    assert!(
        ledger(&fixture).is_empty(),
        "a built-in list is no signed one"
    );
}

/// The command starts under the other version, so its saved list is not the one
/// of the AFT that checks the write.
#[tokio::test]
async fn a_command_started_by_another_version_keeps_the_class_it_started_with() {
    let _lock = crate::test_env::process_env_lock();
    let updated = OtherVersionForTest::with("release create", None);
    let fixture = Fixture::new_with_options(false, options(true)).await;
    posts(&fixture, "same-version").await;
    drop(updated);
    posts(&fixture, "way-back").await;

    // What the start did not give to the bot stays closed, also when the AFT
    // that checks the write would give it.
    let stricter = OtherVersionForTest::with("issue comment", Some("admin"));
    let fixture = Fixture::new_with_options(false, options(true)).await;
    drop(stricter);
    refuses(&fixture, "looser-now", "classification_changed").await;
}

/// Refused because nobody can tell whose repository it is. The answer names
/// `reason`.
async fn stays_unsent(fixture: &Fixture, nonce: &str, reason: &str) {
    let before = sends(fixture);
    let answer = post(fixture, nonce).await;
    assert_eq!(
        (&answer.data["refusal_code"], &answer.data["reason"]),
        (&json!("task_gh_authority_unavailable"), &json!(reason)),
        "{nonce}"
    );
    assert_eq!(sends(fixture), before, "{nonce}");
}

#[tokio::test]
async fn a_running_command_writes_only_while_service_connections_decides() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, options(true)).await;
    for turn in 0..2 {
        posts(&fixture, &format!("decided-{turn}")).await;
        decide(&state_root(&fixture), false);
        let nonce = format!("undecided-{turn}");
        stays_unsent(&fixture, &nonce, "current_manifest_unverifiable").await;
        decide(&state_root(&fixture), true);
    }
    posts(&fixture, "decided-again").await;
}

/// The answer that changes who decides can arrive between the first check of a
/// write and its send.
#[tokio::test]
async fn a_write_is_not_sent_when_nobody_decides_any_more_at_its_send() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, options(true)).await;
    let root = state_root(&fixture);
    fixture.partners(|partners| {
        let read = partners.bindings().clone();
        *partners.bindings_mut() = Arc::new(move |project, session| {
            decide(&root, false);
            read(project, session)
        });
    });
    stays_unsent(&fixture, "before-the-send", "current_manifest_unverifiable").await;

    let fixture = Fixture::new_with_options(false, options(true)).await;
    let root = state_root(&fixture);
    fixture.partners(|partners| {
        let reserve = partners.reserve().clone();
        *partners.reserve_mut() = Arc::new(move |project, session, scope, body| {
            decide(&root, false);
            reserve(project, session, scope, body)
        });
    });
    stays_unsent(&fixture, "at-the-send", "policy_changed").await;
}

/// An older AFT decodes every saved record and refuses a list it can't verify.
/// It must not find a number there that its own lists would have to exceed.
#[tokio::test]
async fn a_saved_record_keeps_the_shape_that_older_versions_read() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, options(true)).await;
    let conn = fixture.service.store.test_connect().unwrap();
    let record: String = conn
        .query_row(
            "SELECT record_json FROM gh_speech_authorities WHERE incarnation=?1",
            [&fixture.incarnation],
            |row| row.get(0),
        )
        .unwrap();
    let policy = serde_json::from_str::<Value>(&record).unwrap()["policy"].clone();
    let mut keys: Vec<_> = policy.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["artifact_id", "digest", "signed_envelope", "version"]
    );
    assert_eq!(policy["version"], 1);
    assert!(ledger(&fixture).is_empty());
}
