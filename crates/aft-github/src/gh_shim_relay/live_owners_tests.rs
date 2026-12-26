use super::daemon_fixture::{fake_daemon, DaemonScript, FakeDaemon};
use super::*;
use crate::gh_shim::live_owners::{for_root, forget_for_test, OwnerView};
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

const LIST_REQUEST: &[u8] = include_bytes!("../../fixtures/plexus/live-owners/list.request.json");
const LIST_REPLY: &str = include_str!("../../fixtures/plexus/live-owners/list.reply.json");

/// What the fake Service Connections answers, changed while a test runs.
#[derive(Clone)]
struct Provider(Arc<Mutex<(Value, Value)>>);

impl Provider {
    fn new(description: Value, list: Value) -> Self {
        Self(Arc::new(Mutex::new((description, list))))
    }

    fn set(&self, description: Value, list: Value) {
        *self.0.lock().unwrap() = (description, list);
    }

    fn script(&self) -> DaemonScript {
        let answers = Arc::clone(&self.0);
        DaemonScript {
            reply: Some(Arc::new(move |body, scope| {
                let answers = answers.lock().unwrap();
                if body["name"] == "role.describe" {
                    answers.0.clone()
                } else if body["arguments"]["action"] == LIST_ACTION {
                    assert_eq!(scope, None, "the list belongs to no session");
                    answers.1.clone()
                } else {
                    json!({"result": {"repo_binding_generation": 6, "bindings": []}})
                }
            })),
            ..Default::default()
        }
    }
}

fn offered() -> Value {
    json!({"capabilities": [CAPABILITY]})
}

fn recorded_list() -> Value {
    serde_json::from_str(LIST_REPLY).unwrap()
}

fn list_with_generation(generation: u64) -> Value {
    let mut list = recorded_list();
    list["result"]["generation"] = generation.into();
    list
}

struct Fixture {
    root: tempfile::TempDir,
    daemon: FakeDaemon,
    relay: GhRelay,
}

impl Fixture {
    async fn new(provider: &Provider) -> Self {
        Self::with_script(provider.script()).await
    }

    async fn with_script(script: DaemonScript) -> Self {
        let root = tempfile::tempdir().unwrap();
        let daemon = fake_daemon(script).await;
        let relay = Self::connect(&daemon, root.path()).await;
        Self {
            root,
            daemon,
            relay,
        }
    }

    async fn connect(daemon: &FakeDaemon, root: &std::path::Path) -> GhRelay {
        let owners = for_root(root);
        let transport = SubcRelayTransport::with_owners(PathBuf::from("/nonexistent"), owners);
        *transport.consumer.lock().await = Some(Arc::new(daemon.consumer().await));
        GhRelay { transport }
    }

    /// Forget the daemon's memory and connect again, as an AFT restart does.
    async fn restart(&mut self) {
        forget_for_test(self.root.path());
        self.relay = Self::connect(&self.daemon, self.root.path()).await;
    }

    /// The probe every new connection starts.
    async fn probe(&self) {
        let consumer = self.relay.transport.consumer().await.unwrap();
        self.relay
            .transport
            .write_capabilities
            .discover(consumer)
            .unwrap()
            .await
            .unwrap();
    }

    fn view(&self) -> OwnerView {
        self.relay.transport.live_owners.view()
    }

    fn owner(&self, repository: &str) -> Option<String> {
        match self.view() {
            OwnerView::Live(Some(list)) => list.owner(repository).map(str::to_string),
            _ => None,
        }
    }

    fn file(&self) -> std::path::PathBuf {
        self.root.path().join("gh-live-owners.json")
    }

    fn lists_read(&self) -> usize {
        self.daemon
            .requests()
            .iter()
            .filter(|body| body["arguments"]["action"] == LIST_ACTION)
            .count()
    }

    /// The refresh a shell start or a write makes after its binding read.
    async fn refresh(&self, agent: &str, generation: u64, repositories: &[&str]) {
        let rows: Vec<_> = repositories
            .iter()
            .map(|repository| json!({"repository":repository,"agent_id":agent,"app_handle_id":"app"}))
            .collect();
        let observed = Observed::from_reply(
            &json!({"result":{"repo_binding_generation":generation,"bindings":rows}}),
            agent,
        )
        .unwrap();
        let budget = tokio::time::Instant::now() + Duration::from_secs(6);
        self.relay.refresh_owners(&observed, budget).await;
    }
}

#[tokio::test]
async fn without_the_mark_nothing_is_requested_or_written() {
    let provider = Provider::new(
        json!({"capabilities": [capabilities::ACTION_DIGEST_CAPABILITY]}),
        recorded_list(),
    );
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    fixture.refresh("agent-x", 99, &["o/new"]).await;
    assert_eq!(fixture.view(), OwnerView::Undecided);
    assert_eq!(
        fixture.daemon.requests(),
        [json!({"name":"role.describe","arguments":{}})]
    );
    assert_eq!(fixture.root.path().read_dir().unwrap().count(), 0);
}

/// The generation stays when AFT's permission for a bot is taken away or given
/// back, because every bot write that is under way names it.
#[tokio::test]
async fn a_changed_permission_makes_the_next_command_read_the_list() {
    let list = |usable: bool| {
        let row = json!([{"repository":"o/a","agent_id":"agent-y","app_handle_id":"app","reason":"no_permission"}]);
        let (bindings, unusable) = if usable {
            (row, json!([]))
        } else {
            (json!([]), row)
        };
        json!({"bindings":bindings,"unusable":unusable})
    };
    let reply = |usable: bool, number: &str| {
        let mut reply = list(usable);
        reply[number] = 8.into();
        json!({"result": reply})
    };
    let provider = Provider::new(offered(), reply(true, "generation"));
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    assert_eq!(fixture.owner("o/a").as_deref(), Some("agent-y"));
    for usable in [false, true, false, true] {
        provider.set(offered(), reply(usable, "generation"));
        let before = fixture.lists_read();
        for _ in 0..2 {
            let binding = reply(usable, "repo_binding_generation");
            let observed = Observed::from_reply(&binding, "agent-y").unwrap();
            let budget = tokio::time::Instant::now() + Duration::from_secs(6);
            fixture.relay.refresh_owners(&observed, budget).await;
        }
        assert_eq!(fixture.lists_read(), before + 1, "one read for one change");
        assert_eq!(fixture.owner("o/a").is_some(), usable);
    }
}

#[tokio::test]
async fn the_mark_reads_the_recorded_list_with_the_recorded_request() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    assert_eq!(serde_json::to_vec(&list_call()).unwrap(), LIST_REQUEST);
    let sent = fixture.daemon.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(serde_json::to_vec(&sent[1]).unwrap(), LIST_REQUEST);
    for (repository, agent) in [("o/x", "agent-x"), ("o/a", "agent-y"), ("o/z", "agent-y")] {
        assert_eq!(fixture.owner(repository).as_deref(), Some(agent));
    }
    let file: Value = serde_json::from_slice(&std::fs::read(fixture.file()).unwrap()).unwrap();
    assert_eq!(
        file,
        json!({"format_version":1,"generation":6,"repositories":{
            "o/a":"agent-y","o/x":"agent-x","o/z":"agent-y"}})
    );
}

#[tokio::test]
async fn the_mode_survives_a_restart_and_an_unreachable_service_until_a_describe_ends_it() {
    let provider = Provider::new(offered(), recorded_list());
    let mut fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    // The service answers with an error object, as it does while it starts.
    provider.set(
        json!({"error":{"code":"unavailable"}}),
        json!({"error":{"code":"unavailable"}}),
    );
    fixture.restart().await;
    assert_eq!(fixture.owner("o/x").as_deref(), Some("agent-x"));
    fixture.probe().await;
    assert_eq!(fixture.owner("o/x").as_deref(), Some("agent-x"));
    assert!(fixture.file().is_file());

    provider.set(json!({"capabilities":[]}), recorded_list());
    fixture.restart().await;
    fixture.probe().await;
    assert_eq!(fixture.view(), OwnerView::Undecided);
    assert!(!fixture.file().exists());
}

#[tokio::test]
async fn an_older_describe_answer_cannot_undo_a_newer_one() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    let owners = Arc::clone(&fixture.relay.transport.live_owners);
    let consumer = fixture.relay.transport.consumer().await.unwrap();
    let (old, new) = (owners.describe_started(), owners.describe_started());
    for (number, answer) in [(new, offered()), (old, json!({"capabilities":[]}))] {
        described(
            &owners,
            &consumer,
            number,
            Some(&answer),
            AfterDescribe::ReadList,
        )
        .await;
    }
    assert_eq!(fixture.owner("o/x").as_deref(), Some("agent-x"));

    // A list read that began before the capability went away must not bring it back.
    let started = owners.read_started();
    owners.described(owners.describe_started(), false);
    owners.list_read(
        started,
        Ok(OwnerList::from_reply(&recorded_list()).unwrap()),
    );
    assert_eq!(fixture.view(), OwnerView::Undecided);
}

#[tokio::test]
async fn only_a_moved_generation_reads_the_list_again() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    for _ in 0..3 {
        fixture.refresh("agent-x", 6, &["o/x"]).await;
    }
    assert_eq!(
        fixture.lists_read(),
        1,
        "an unchanged generation costs no call"
    );

    let mut moved = list_with_generation(7);
    moved["result"]["bindings"][1]["repository"] = json!("o/new");
    provider.set(offered(), moved);
    fixture.refresh("agent-x", 7, &["o/new"]).await;
    assert_eq!(fixture.lists_read(), 2);
    assert_eq!(fixture.owner("o/new").as_deref(), Some("agent-x"));
    assert_eq!(fixture.owner("o/x"), None);
}

#[tokio::test]
async fn shells_that_start_together_share_one_list_read() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    provider.set(offered(), list_with_generation(7));
    tokio::join!(
        fixture.refresh("agent-x", 7, &["o/x"]),
        fixture.refresh("agent-y", 7, &["o/a", "o/z"]),
        fixture.refresh("agent-x", 7, &["o/x"]),
    );
    assert_eq!(fixture.lists_read(), 2);
}

#[tokio::test]
async fn a_bot_granted_after_the_list_read_works_with_one_more_read() {
    // Service Connections counts bindings, not permissions, so a permission
    // given after the repository was connected leaves the generation alone.
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    let mut granted = recorded_list();
    granted["result"]["bindings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"agent_id":"agent-x","app_handle_id":"app-x","repository":"o/late"}));
    provider.set(offered(), granted);
    fixture.refresh("agent-x", 6, &["o/late", "o/x"]).await;
    assert_eq!(fixture.lists_read(), 2);
    assert_eq!(fixture.owner("o/late").as_deref(), Some("agent-x"));
    fixture.refresh("agent-x", 6, &["o/late", "o/x"]).await;
    assert_eq!(fixture.lists_read(), 2);

    // A difference that a fresh list confirms is not asked about again, until
    // either answer changes.
    fixture
        .refresh("agent-x", 6, &["o/disabled", "o/late", "o/x"])
        .await;
    fixture
        .refresh("agent-x", 6, &["o/disabled", "o/late", "o/x"])
        .await;
    assert_eq!(fixture.lists_read(), 3);
    fixture.refresh("agent-x", 6, &["o/late"]).await;
    assert_eq!(fixture.lists_read(), 4);
}

#[tokio::test]
async fn an_unusable_list_keeps_the_last_good_one_and_never_loses_its_owners() {
    let duplicate = {
        let mut list = list_with_generation(7);
        list["result"]["bindings"][1]["repository"] = json!("O/A");
        list
    };
    let empty_agent = {
        let mut list = list_with_generation(7);
        list["result"]["bindings"][0]["agent_id"] = json!("");
        list
    };
    let empty_handle = {
        let mut list = list_with_generation(7);
        list["result"]["bindings"][0]["app_handle_id"] = json!("");
        list
    };
    for bad in [
        json!({"error":{"code":"unavailable"}}),
        json!({"result":{"bindings":[]}}),
        json!({"result":{"generation":7}}),
        json!("not a list"),
        duplicate,
        empty_agent,
        empty_handle,
    ] {
        let provider = Provider::new(offered(), bad.clone());
        let fixture = Fixture::new(&provider).await;
        fixture.probe().await;
        assert_eq!(fixture.view(), OwnerView::Live(None), "{bad}");
        assert_eq!(
            std::fs::read_to_string(fixture.file()).unwrap(),
            r#"{"format_version":1}"#
        );

        provider.set(offered(), recorded_list());
        fixture.refresh("agent-x", 6, &["o/x"]).await;
        let good = fixture.view();
        assert!(matches!(good, OwnerView::Live(Some(_))));
        provider.set(offered(), bad.clone());
        fixture.refresh("agent-x", 7, &["o/x"]).await;
        assert_eq!(fixture.view(), good, "{bad}");
    }
}

#[tokio::test]
async fn a_silent_list_read_ends_inside_the_callers_budget() {
    let root = tempfile::tempdir().unwrap();
    let daemon = fake_daemon(DaemonScript {
        silence_describe: true,
        ..Default::default()
    })
    .await;
    let relay = Fixture::connect(&daemon, root.path()).await;
    let owners = &relay.transport.live_owners;
    owners.list_read(0, Ok(OwnerList::from_reply(&recorded_list()).unwrap()));
    // The fake is silent for `role.describe` only, so hold the read itself.
    let _other_reader = owners.reading.lock().await;
    let observed = Observed::from_reply(
        &json!({"repo_binding_generation":9,"bindings":[]}),
        "agent-x",
    )
    .unwrap();
    for (budget, most) in [(6_000, 2_500), (400, 390), (100, 90)] {
        let began = std::time::Instant::now();
        relay
            .refresh_owners(
                &observed,
                tokio::time::Instant::now() + Duration::from_millis(budget),
            )
            .await;
        assert!(began.elapsed() < Duration::from_millis(most), "{budget}");
    }
    assert!(owners.has_list());
}

#[tokio::test]
async fn a_changed_catalog_entry_is_described_and_read_again() {
    follows_the_catalog_entry(false).await;
}

#[tokio::test]
async fn an_older_daemons_whole_list_is_followed_the_same_way() {
    follows_the_catalog_entry(true).await;
}

async fn follows_the_catalog_entry(whole_lists_only: bool) {
    let provider = Provider::new(json!({"capabilities":[]}), recorded_list());
    let module = |version: &str| json!([{"module_id":PLEXUS_MODULE_ID,"module_version":version,"state":"running","roles":[],"control_ops":[]}]);
    let catalog = Arc::new(Mutex::new((1, module("1"))));
    let describes = Arc::new(AtomicUsize::new(0));
    let mut script = provider.script();
    script.catalog = Some(Arc::clone(&catalog));
    script.whole_lists_only = whole_lists_only;
    let answer = script.reply.take().unwrap();
    let counted = Arc::clone(&describes);
    script.reply = Some(Arc::new(move |body, scope| {
        if body["name"] == "role.describe" {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        answer(body, scope)
    }));
    let fixture = Fixture::with_script(script).await;
    let transport = &fixture.relay.transport;
    let consumer = transport.consumer().await.unwrap();
    transport
        .catalog_watch
        .follow(&transport.live_owners, &consumer);
    // Any request lets the fake push the current generation to the watch.
    let nudge = || async {
        let call = agent_bindings_call("agent-x");
        transport.plexus("/p", "nudge", None, call).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    for _ in 0..10 {
        nudge().await;
    }
    assert_eq!(describes.load(Ordering::SeqCst), 0, "nothing changed yet");

    provider.set(offered(), recorded_list());
    *catalog.lock().unwrap() = (2, module("2"));
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.owner("o/x").is_none() {
            nudge().await;
        }
    })
    .await
    .expect("the new version is asked for its list");
    assert_eq!(describes.load(Ordering::SeqCst), 1);
    let sessions: Vec<_> = fixture
        .daemon
        .opens()
        .iter()
        .filter_map(|open| open["identity"]["session"].as_str().map(str::to_string))
        .collect();
    assert!(
        sessions.contains(&capabilities::CATALOG_WATCH_SESSION.to_string()),
        "{sessions:?}"
    );

    // Another module's entry is not a reason to ask.
    let mut modules = module("2");
    modules
        .as_array_mut()
        .unwrap()
        .push(json!({"module_id":"other","state":"running","roles":[],"control_ops":[]}));
    *catalog.lock().unwrap() = (3, modules);
    for _ in 0..10 {
        nudge().await;
    }
    assert_eq!(describes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.lists_read(), 1);
    // Every change of any module leads to a request, so it must be a small one.
    let asked = fixture.daemon.log.lock().unwrap().catalog_lists.clone();
    assert!(asked.len() >= 3, "{asked:?}");
    assert!(
        asked
            .iter()
            .all(|body| body["module_id"] == PLEXUS_MODULE_ID),
        "{asked:?}"
    );
}

#[tokio::test]
async fn descriptions_asked_for_at_the_same_time_all_arrive() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    let consumer = fixture.relay.transport.consumer().await.unwrap();
    let mut failures = Vec::new();
    for _ in 0..100 {
        let (probe, watch, start) = tokio::join!(
            capabilities::describe(&consumer, capabilities::PROBE_SESSION),
            capabilities::describe(&consumer, capabilities::CATALOG_WATCH_SESSION),
            capabilities::describe(&consumer, capabilities::SHELL_START_SESSION),
        );
        failures.extend([probe, watch, start].into_iter().filter_map(Result::err));
    }
    assert_eq!(failures, Vec::<String>::new());
}

#[tokio::test]
async fn a_tool_error_is_a_failed_description_and_not_a_lost_capability() {
    let provider = Provider::new(offered(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    fixture.probe().await;
    let owners = Arc::clone(&fixture.relay.transport.live_owners);
    let consumer = fixture.relay.transport.consumer().await.unwrap();
    for answer in [
        json!({"isError":true,"content":[]}),
        json!({"isError":true,"content":[{"type":"text","text":"{\"capabilities\":[]}"}]}),
        json!({"content":[{"type":"text","text":"{\"error\":{\"code\":\"unavailable\"}}"}]}),
    ] {
        described(
            &owners,
            &consumer,
            owners.describe_started(),
            Some(&answer),
            AfterDescribe::ReadList,
        )
        .await;
        assert_eq!(fixture.owner("o/x").as_deref(), Some("agent-x"), "{answer}");
    }
}

#[tokio::test]
async fn a_shell_start_finds_live_ownership_after_a_failed_description() {
    let unavailable = json!({"error":{"code":"unavailable"}});
    let provider = Provider::new(unavailable.clone(), recorded_list());
    let fixture = Fixture::new(&provider).await;
    let start = || {
        fixture
            .relay
            .describe_first(tokio::time::Instant::now() + Duration::from_secs(6))
    };
    fixture.probe().await;
    provider.set(offered(), recorded_list());
    start().await;
    assert_eq!(fixture.owner("o/x").as_deref(), Some("agent-x"));
    let asked = fixture.daemon.requests().len();
    assert_eq!(asked, 3, "two descriptions and one list");
    start().await;
    assert_eq!(fixture.daemon.requests().len(), asked);
}

#[tokio::test]
async fn a_silent_description_at_a_shell_start_ends_inside_the_budget() {
    let root = tempfile::tempdir().unwrap();
    let daemon = fake_daemon(DaemonScript {
        silence_describe: true,
        ..Default::default()
    })
    .await;
    for (budget, most) in [(6_000, 2_500), (400, 390), (100, 90)] {
        forget_for_test(root.path());
        let relay = Fixture::connect(&daemon, root.path()).await;
        let owners = &relay.transport.live_owners;
        owners.describe_failed(owners.describe_started());
        let began = std::time::Instant::now();
        relay
            .describe_first(tokio::time::Instant::now() + Duration::from_millis(budget))
            .await;
        assert!(began.elapsed() < Duration::from_millis(most), "{budget}");
        assert_eq!(owners.view(), OwnerView::Undecided);
    }
}
