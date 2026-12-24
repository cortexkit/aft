//! The start of a command while nobody set `github.shim`: what it learns from a
//! fake Service Connections, and how long it waits for that.

use super::*;
use crate::config::GithubConfig;
use aft_engine::gh_shim::automatic as mode;

const REPO: &str = "live/only";
const AGENT: &str = "agent-live";

fn unset() -> GithubConfig {
    GithubConfig {
        shim_automatic: true,
        ..Default::default()
    }
}

pub(super) fn launch() -> mode::Switched {
    mode::launch(&unset())
}

fn customer() -> LaunchOptions {
    LaunchOptions {
        sdk_daemon: true,
        foreground: true,
        repository: Some(REPO.into()),
        agent: Some(AGENT.into()),
        no_signed_list: true,
        automatic: true,
        description: Some(json!({"capabilities":["plexus:github.bindings-authority/v1"]})),
        ..Default::default()
    }
}

async fn start_command(fixture: &Fixture) -> crate::gh_shim_ticket::ScopedTicket {
    // The mode belongs to the thread that starts the command.
    super::admission::call_ticket_after(fixture, || std::mem::forget(launch()))
        .await
        .0
}

fn provisioned(ticket: &crate::gh_shim_ticket::ScopedTicket) -> bool {
    aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap())
        .unwrap()
        .prepared()
        .provisioned()
}

/// An answer that comes too late for one command counts for the next.
async fn soon(what: &str, mut holds: impl FnMut() -> bool) {
    for _ in 0..200 {
        if holds() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_bot_turns_the_shim_on_and_no_bot_leaves_it_off() {
    let _lock = crate::test_env::process_env_lock();
    for connected in [true, false] {
        let mut options = customer();
        if !connected {
            options.owner_list = Some(json!({"result":{"generation":0,"bindings":[]}}));
        }
        let fixture = Fixture::new_with_options(false, options).await;
        let list = fixture._dir.path().join("shim/gh-live-owners.json");
        soon("the first command asks for the list", || {
            fs::read_to_string(&list).is_ok_and(|text| text.contains("generation"))
        })
        .await;
        assert_eq!(mode::interposed(&unset()), connected);
        let next = start_command(&fixture).await;
        assert_eq!(provisioned(&next), connected);
    }
}

/// AFT holds a list without the bot. Connecting it moved the generation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_connected_since_the_last_command_counts_at_the_next_start() {
    let _lock = crate::test_env::process_env_lock();
    let mut options = customer();
    options.owner_file = Some(json!({"format_version":1,"generation":3,"repositories":{}}));
    let _fixture = Fixture::new_with_options(false, options).await;
    soon("the new bot is known", || mode::interposed(&unset())).await;
}

/// The first read of the list failed on a computer without any agent. A plain
/// command there must end that, or every write to GitHub stays refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_of_a_session_without_an_agent_asks_for_the_missing_list() {
    let _lock = crate::test_env::process_env_lock();
    let mut options = customer();
    options.automatic = false;
    options.owner_list = Some(json!({"result":{"generation":0,"bindings":[]}}));
    let fixture = Fixture::new_with_options(false, options).await;
    let state = fixture._dir.path().join("shim");
    let missing = json!({"format_version":1});
    aft_engine::gh_shim::live_owners::decide_for_test(&state, Some(&missing));
    assert!(mode::interposed(&unset()), "any repository may have a bot");
    let ctx = Arc::clone(&fixture.ctx);
    ctx.update_config(|config| config.github = unset());
    let request: crate::protocol::RawRequest =
        serde_json::from_value(json!({"id":"plain","command":"bash","params":{"command":"true"}}))
            .unwrap();
    tokio::task::spawn_blocking(move || crate::commands::bash::handle(&request, &ctx))
        .await
        .unwrap();
    soon("the list arrives", || !mode::interposed(&unset())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_service_connections_holds_no_command_up() {
    let _lock = crate::test_env::process_env_lock();
    let mut options = customer();
    options.slow = Duration::from_secs(8);
    // It is known to decide, so each start asks it for this agent's bots.
    options.owner_file = Some(json!({"format_version":1,"generation":4,"repositories":{}}));
    let began = std::time::Instant::now();
    let fixture = Fixture::new_with_options(false, options).await;
    let ticket = start_command(&fixture).await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(!provisioned(&ticket));
    assert!(!mode::interposed(&unset()), "no bot is known yet");
}

/// Also with the setting on: the refusal is the same, only its words are new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_with_another_agents_bot_refuses_a_write_and_says_whose_it_is() {
    let _lock = crate::test_env::process_env_lock();
    for automatic in [true, false] {
        let mut options = customer();
        options.automatic = automatic;
        options.owner = Some("agent-other".into());
        options.owner_file =
            Some(json!({"format_version":1,"generation":4,"repositories":{REPO:"agent-other"}}));
        let fixture = Fixture::new_with_options(false, options).await;
        assert!(mode::interposed(&unset()), "the repository has a bot");
        let answer = fixture.post(true, "another-agents-bot").await;
        assert!(!answer.ok);
        assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
        assert_eq!(answer.data["reason"], "binding_unverifiable");
        assert_eq!(answer.data["message"], "the bot of live/only belongs to another Fonso (agent-other), so this one can't write there. Nothing was sent; reads still work. Ask that Fonso to write it, or tell the person.");
        assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
    }
}

/// The bot belongs to this very agent, but AFT may not use it any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_that_aft_may_not_use_writes_for_nobody() {
    let _lock = crate::test_env::process_env_lock();
    for (reason, expected) in [
        ("no_permission", "This repository's GitHub bot can't be used: AFT's permission for it was removed with `ck plexus-admin revoke-grant`. `ck plexus-admin handle-grant` gives it back. Nothing was sent."),
        ("new", "This repository's GitHub bot can't be used right now. Nothing was sent."),
    ] {
        let mut options = customer();
        options.owner_list = Some(json!({"result":{"generation":4,"bindings":[],"unusable":[
            {"repository":REPO,"agent_id":AGENT,"reason":reason}]}}));
        options.owner_file = Some(
            json!({"format_version":1,"generation":3,"repositories":{REPO:AGENT}}),
        );
        let fixture = Fixture::new_with_options(false, options).await;
        let answer = fixture.post(true, "unusable-bot").await;
        assert!(!answer.ok);
        assert_eq!(answer.data["message"], expected);
        assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
    }
}
