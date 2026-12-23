//! Bot writes while Service Connections decides who owns a repository: a real
//! shell start, the daemon's write checks, and a fake Service Connections.

use super::admission::call_ticket;
use super::*;

const REPO: &str = "live/only";
const AGENT: &str = "agent-live";

fn owners(generation: u64, rows: &[(&str, &str)]) -> Value {
    let repositories: HashMap<_, _> = rows.iter().copied().collect();
    json!({"format_version":1,"generation":generation,"repositories":repositories})
}

/// A bot only Service Connections knows; its fake answers generation 4.
fn live_only(owner_file: Value) -> LaunchOptions {
    LaunchOptions {
        sdk_daemon: true,
        repository: Some(REPO.into()),
        agent: Some(AGENT.into()),
        unsigned: true,
        owner_file: Some(owner_file),
        ..Default::default()
    }
}

/// What Service Connections was asked, in order, without the writes.
fn asked(fixture: &Fixture) -> Vec<String> {
    fixture
        .sdk
        .as_ref()
        .unwrap()
        .requests()
        .iter()
        .filter_map(|body| {
            let arguments = &body["arguments"];
            let name = arguments["op"].as_str().or(arguments["action"].as_str())?;
            (name != "bot_request").then(|| name.to_string())
        })
        .collect()
}

fn sends(fixture: &Fixture) -> usize {
    fixture.plex.state.lock().unwrap().sends
}

fn file(fixture: &Fixture) -> Value {
    let path = fixture._dir.path().join("shim/gh-live-owners.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn a_bot_only_service_connections_knows_writes_without_an_extra_call() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, live_only(owners(4, &[(REPO, AGENT)]))).await;
    let answer = fixture.post(false, "live-only").await;
    assert!(answer.ok, "{:?}", answer.data);
    assert_eq!(sends(&fixture), 1);
    assert_eq!(
        asked(&fixture),
        ["bindings.read_for_agent", "bindings.read_for_agent"],
        "one read at the shell start and one before the write"
    );
}

#[tokio::test]
async fn a_connected_or_newly_permitted_bot_works_at_the_next_shell_start() {
    let _lock = crate::test_env::process_env_lock();
    // Connecting a repository moves the generation to 4. A permission given
    // after that leaves it alone, so the daemon may hold a list of the same
    // generation that lacks the bot.
    for known in [3, 4] {
        let fixture =
            Fixture::new_with_options(false, live_only(owners(known, &[("o/other", AGENT)]))).await;
        assert_eq!(
            asked(&fixture),
            ["bindings.read_for_agent", "github.bindings.list"]
        );
        assert_eq!(
            file(&fixture),
            owners(4, &[(REPO, AGENT)]),
            "the shell must find the new owner when it starts"
        );
        let answer = fixture.post(false, "connected").await;
        assert!(answer.ok, "{known}: {:?}", answer.data);
        assert_eq!(asked(&fixture).len(), 3, "{known}: one extra call in all");
    }
}

#[tokio::test]
async fn a_moved_or_signed_only_repository_is_refused_for_its_old_agent() {
    let _lock = crate::test_env::process_env_lock();
    // The signed list still names this agent for the repository.
    let mut options = live_only(owners(4, &[(REPO, AGENT)]));
    options.unsigned = false;
    let fixture = Fixture::new_with_options(false, options).await;
    assert!(fixture.post(false, "before-the-move").await.ok);
    {
        let mut state = fixture.plex.state.lock().unwrap();
        state.agent = "agent-new-owner".into();
        state.generation = 5;
    }
    let answer = fixture.post(false, "after-the-move").await;
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["reason"], "binding_unverifiable");
    assert_eq!(sends(&fixture), 1);
    assert_eq!(file(&fixture), owners(5, &[(REPO, "agent-new-owner")]));
    let ticket = call_ticket(&fixture).await;
    let speech =
        aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap()).unwrap();
    assert_eq!(
        speech.prepared().denial().unwrap().reason,
        "binding_unverifiable"
    );
}

#[tokio::test]
async fn the_list_decides_even_when_the_binding_read_still_names_the_agent() {
    let _lock = crate::test_env::process_env_lock();
    // Service Connections keeps a disabled bot in the binding read and leaves
    // it out of the list.
    let mut options = live_only(owners(4, &[]));
    options.unsigned = false;
    options.owner_list = Some(json!({"result":{"generation":4,"bindings":[]}}));
    let fixture = Fixture::new_with_options(false, options).await;
    for nonce in ["disabled-1", "disabled-2"] {
        let answer = fixture.post(false, nonce).await;
        assert_eq!(answer.data["refusal_code"], "task_gh_identity_conflict");
        assert_eq!(answer.data["reason"], "binding_changed");
    }
    assert_eq!(sends(&fixture), 0);
    let lists = asked(&fixture)
        .iter()
        .filter(|name| *name == "github.bindings.list")
        .count();
    assert_eq!(lists, 1, "a confirmed difference is not asked about again");
}

#[tokio::test]
async fn without_any_usable_list_a_write_is_refused_as_unverifiable() {
    let _lock = crate::test_env::process_env_lock();
    let mut options = live_only(json!({"format_version":1}));
    options.unsigned = false;
    options.foreground = true;
    options.owner_list = Some(json!({"error":{"code":"unavailable"}}));
    let fixture = Fixture::new_with_options(false, options).await;
    let answer = fixture.post(true, "no-list").await;
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["reason"], "binding_unverifiable");
    assert_eq!(sends(&fixture), 0);

    // The service recovers: the next shell start reads the list and works.
    fixture.plex.state.lock().unwrap().owner_list = None;
    let ticket = call_ticket(&fixture).await;
    let speech =
        aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap()).unwrap();
    assert!(speech.prepared().denial().is_none());
}

#[tokio::test]
async fn a_forged_file_sends_nothing_for_another_agents_repository() {
    let _lock = crate::test_env::process_env_lock();
    // The daemon even loaded the forged file, as after a restart: it gives
    // this agent a repository that belongs to another one.
    let mut options = live_only(owners(4, &[(REPO, AGENT)]));
    options.foreground = true;
    let fixture = Fixture::new_with_options(false, options).await;
    fixture.plex.state.lock().unwrap().agent = "agent-real-owner".into();
    let answer = fixture.post(true, "forged").await;
    assert!(!answer.ok, "{:?}", answer.data);
    assert_eq!(sends(&fixture), 0);
    assert_eq!(
        file(&fixture),
        owners(4, &[(REPO, "agent-real-owner")]),
        "the contradiction replaced the forged owner"
    );
}

#[tokio::test]
async fn the_first_switch_to_live_ownership_survives_a_failed_description() {
    let _lock = crate::test_env::process_env_lock();
    let mut options = live_only(json!({}));
    options.owner_file = None;
    options.foreground = true;
    let fixture = Fixture::new_with_options(false, options).await;
    let describes = || {
        let requests = fixture.sdk.as_ref().unwrap().requests();
        let asked = requests
            .iter()
            .filter(|body| body["name"] == "role.describe");
        asked.count()
    };
    assert_eq!(describes(), 0, "a shell start has no reason to ask");
    // Service Connections was updated and did not answer while it started.
    aft_engine::gh_shim::live_owners::fail_describe_for_test(&fixture._dir.path().join("shim"));
    fixture.plex.state.lock().unwrap().description =
        json!({"capabilities":["plexus:github.bindings-authority/v1"]});
    for _ in 0..2 {
        let ticket = call_ticket(&fixture).await;
        let speech =
            aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap())
                .unwrap();
        assert!(speech.prepared().denial().is_none());
        assert_eq!(describes(), 1);
    }
    assert_eq!(file(&fixture), owners(4, &[(REPO, AGENT)]));
}
