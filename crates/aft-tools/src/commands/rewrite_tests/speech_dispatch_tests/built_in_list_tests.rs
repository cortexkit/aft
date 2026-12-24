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
fn options(signed_list: bool, live: bool) -> LaunchOptions {
    LaunchOptions {
        repository: Some(REPO.into()),
        agent: Some(AGENT.into()),
        no_signed_list: !signed_list,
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

/// The rows of the ledger of signed lists, which an older AFT reads and which
/// only lets numbers rise.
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
        let worker = switched_on.then(aft_engine::gh_shim::manifest_sync::switch_on_for_test);
        let mut options = options(false, false);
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
    for signed_list in [false, true] {
        let fixture = Fixture::new_with_options(false, options(signed_list, true)).await;
        let signed = ledger(&fixture);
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
        assert_eq!(ledger(&fixture), signed, "a built-in list is no signed one");
        assert!(signed.is_empty());
    }
}

/// The command starts under the other version, so its saved list is not the one
/// of the AFT that checks the write.
#[tokio::test]
async fn a_command_started_by_another_version_keeps_the_class_it_started_with() {
    let _lock = crate::test_env::process_env_lock();
    let updated = OtherVersionForTest::with("release create", None);
    let fixture = Fixture::new_with_options(false, options(false, true)).await;
    posts(&fixture, "same-version").await;
    drop(updated);
    posts(&fixture, "way-back").await;

    // What the start did not give to the bot stays closed, also when the AFT
    // that checks the write would give it.
    let stricter = OtherVersionForTest::with("issue comment", Some("admin"));
    let fixture = Fixture::new_with_options(false, options(false, true)).await;
    drop(stricter);
    refuses(&fixture, "looser-now", "classification_changed").await;
}

#[tokio::test]
async fn a_command_started_under_the_other_kind_of_list_needs_both_to_allow_it() {
    let _lock = crate::test_env::process_env_lock();
    for started_live in [false, true] {
        let fixture = Fixture::new_with_options(false, options(true, started_live)).await;
        posts(&fixture, "at-the-start").await;
        for (turn, live) in [!started_live, started_live, !started_live]
            .iter()
            .enumerate()
        {
            decide(&state_root(&fixture), *live);
            posts(&fixture, &format!("switch-{turn}")).await;
        }
        decide(&state_root(&fixture), true);
        let stricter = OtherVersionForTest::with("issue comment", None);
        refuses(
            &fixture,
            "missing-from-the-built-in-list",
            "classification_changed",
        )
        .await;
        drop(stricter);
        posts(&fixture, "allowed-again").await;
    }
}

/// The answer that changes who decides can arrive between the first check of a
/// write and its send.
#[tokio::test]
async fn a_switch_during_a_write_checks_the_list_that_decides_then() {
    let _lock = crate::test_env::process_env_lock();
    for allowed in [true, false] {
        let fixture = Fixture::new_with_options(false, options(true, false)).await;
        let _stricter = (!allowed).then(|| OtherVersionForTest::with("issue comment", None));
        let root = state_root(&fixture);
        fixture.partners(|partners| {
            let read = partners.bindings().clone();
            *partners.bindings_mut() = Arc::new(move |project, session| {
                decide(&root, true);
                read(project, session)
            });
        });
        if allowed {
            posts(&fixture, "switched-before-the-send").await;
        } else {
            refuses(
                &fixture,
                "switched-before-the-send",
                "classification_changed",
            )
            .await;
        }

        // Later than that, the write starts over instead of guessing.
        let fixture = Fixture::new_with_options(false, options(true, false)).await;
        let root = state_root(&fixture);
        fixture.partners(|partners| {
            let reserve = partners.reserve().clone();
            *partners.reserve_mut() = Arc::new(move |project, session, scope, body| {
                decide(&root, true);
                reserve(project, session, scope, body)
            });
        });
        let answer = fixture.post(false, "switched-at-the-send").await;
        assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
        assert_eq!(answer.data["reason"], "policy_changed");
        assert_eq!(sends(&fixture), 0);
    }
}

/// An older AFT decodes every saved record and refuses a list it can't verify.
/// It must not find a number there that its own lists would have to exceed.
#[tokio::test]
async fn a_saved_record_keeps_the_shape_that_older_versions_read() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, options(true, true)).await;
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
    // The older version registers its signed list as the first one.
    decide(&state_root(&fixture), false);
    let (signed, _) = fixture.service.register_accepted_policy().unwrap().unwrap();
    fixture.service.store.advance_policy(&signed).unwrap();
    assert!(ledger(&fixture)
        .iter()
        .all(|(artifact, _)| artifact == "gh-routing-manifest"));
}
