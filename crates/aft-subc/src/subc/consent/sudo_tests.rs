use super::*;
use crate::local_secret::cards::{PendingCard, Withdrawal};
use crate::local_secret::sealed_text::SealedText;
use crate::local_secret::statement::fake::{Duration as VaultDuration, Record, StrictVault};
use crate::local_secret::statement::SudoTarget;
use crate::subc::bash::{submit_deferred_bash, BashDeferredCompletion, BashWaitCancel};
use crate::subc::test_support::{route_identity, test_ctx, test_root};
use aft_engine::local_secret::approval::{ApprovalFuture, Consent};
use aft_engine::local_secret::sudo_approval::test_support::{
    self as fakes, unused_approvals, FakeSudo,
};
use aft_engine::secret::vault::Material;
use base64::Engine;
use subc_protocol::scope::ScopeStamp;

const PASSWORD: &str = "invented-password";
const REPLY: Duration = Duration::from_secs(20);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// The person and the card service. A card stays open until the test answers
/// it or AFT withdraws it; the first of the two wins.
#[derive(Default)]
struct Person {
    cards: StdMutex<Vec<Card>>,
    vault: Arc<StrictVault>,
    filed: tokio::sync::Notify,
    changed: tokio::sync::Notify,
}

struct Card {
    params: Value,
    answer: Option<Value>,
    withdrawn: bool,
    /// The answer, with the sealed password, left the card service.
    taken: bool,
}

impl Person {
    fn file(&self, params: Value) -> String {
        let mut cards = self.cards.lock().unwrap();
        cards.push(Card {
            params,
            answer: None,
            withdrawn: false,
            taken: false,
        });
        self.filed.notify_one();
        format!("el_{}", cards.len())
    }

    /// Approve the newest card. False when it was withdrawn before.
    fn approve(&self) -> bool {
        let mut cards = self.cards.lock().unwrap();
        let id = format!("el_{}", cards.len());
        let card = cards.last_mut().expect("a card was filed");
        if card.withdrawn {
            return false;
        }
        card.answer = Some(if card.params["kind"] == "secret_use" {
            let request = card.params["secret_use"]["items"][0]["request_id"].clone();
            self.vault
                .approve(request.as_str().unwrap(), VaultDuration::Once)
                .unwrap();
            json!({"kind":"secret_use", "state":"answered", "secret_use_answer":
                {"items":[{"request_id":request, "decision":"allow"}], "duration":"once"}})
        } else {
            json!({"kind":"consent", "state":"answered", "elicitation_id":id, "round":0,
                "answered_choice_id":"send", "answer_inputs":[seal(&id, &card.params["inputs"][0])]})
        });
        true
    }

    fn state<T>(&self, read: impl FnOnce(&Card) -> T) -> T {
        read(self.cards.lock().unwrap().last().expect("a card was filed"))
    }

    fn filed_count(&self) -> usize {
        self.cards.lock().unwrap().len()
    }

    async fn wait_filed(&self, count: usize) {
        within(async {
            while self.filed_count() < count {
                self.filed.notified().await;
            }
        })
        .await;
    }

    async fn wait_withdrawn(&self) {
        within(async {
            while !self.state(|card| card.withdrawn) {
                self.changed.notified().await;
            }
        })
        .await;
    }
}

/// Seal the password to the card's key, the way the person's device does.
fn seal(id: &str, input: &Value) -> Value {
    use hpke::{aead::ChaCha20Poly1305, kdf::HkdfSha256, kem::X25519HkdfSha256};
    use hpke::{Deserializable, Serializable};
    let base64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let key = base64
        .decode(input["hpke"]["public_key"].as_str().unwrap())
        .unwrap();
    let recipient = <X25519HkdfSha256 as hpke::Kem>::PublicKey::from_bytes(&key).unwrap();
    let info = format!(
        "{{\"card\":\"{id}\",\"field\":\"password\",\"round\":0,\"v\":\"ck-sealed-text/v1\"}}"
    );
    let (enc, mut sender) =
        hpke::setup_sender::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256, _>(
            &hpke::OpModeS::Base,
            &recipient,
            info.as_bytes(),
            &mut rand::rngs::OsRng,
        )
        .unwrap();
    let sealed = sender.seal(PASSWORD.as_bytes(), &[]).unwrap();
    json!({"id":"password", "enc":base64.encode(enc.to_bytes()), "ciphertext":base64.encode(sealed)})
}

impl Consent for Person {
    fn request<'a>(
        &'a self,
        params: Value,
        _: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String> {
        Box::pin(async move {
            crate::local_secret::approval::validate_filed_card(&params).unwrap();
            Ok(self.file(params))
        })
    }

    fn read<'a>(&'a self, id: &'a str, _: bool) -> ApprovalFuture<'a, Value> {
        Box::pin(async move {
            let index: usize = id.strip_prefix("el_").unwrap().parse().unwrap();
            let mut cards = self.cards.lock().unwrap();
            let card = &mut cards[index - 1];
            let kind = card.params["kind"].clone();
            Ok(if card.withdrawn {
                json!({"kind":kind, "state":"withdrawn"})
            } else if let Some(answer) = &card.answer {
                card.taken = true;
                answer.clone()
            } else {
                json!({"kind":kind, "state":"pending"})
            })
        })
    }

    fn withdraw<'a>(
        &'a self,
        card: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
        Box::pin(async move {
            let index: usize = card
                .elicitation_id
                .strip_prefix("el_")
                .unwrap()
                .parse()
                .unwrap();
            self.cards.lock().unwrap()[index - 1].withdrawn = true;
            self.changed.notify_one();
            Withdrawal::Replied
        })
    }
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(REPLY, work)
        .await
        .expect("the test step finished in time")
}

struct Fixture {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    metrics: Arc<DispatchPathMetrics>,
    identity: RouteIdentity,
    stamp: ScopeStamp,
    person: Arc<Person>,
    trusted: Arc<AtomicBool>,
    lost: tokio::sync::watch::Sender<bool>,
    connection: PersistentCancelSignal,
    drain: drain::ModuleDrainWindow,
    /// Milliseconds added to the clock that limits a submitted call's startup.
    startup_clock: &'static AtomicU64,
    _fakes: fakes::Installed,
}

/// One submitted call.
struct Call {
    replies: mpsc::Receiver<BashDeferredCompletion>,
    route: RouteChannel,
    corr: u64,
}

impl Call {
    async fn reply(&mut self) -> Response {
        let done = within(self.replies.recv()).await.expect("the call replied");
        let response = done.response_for_test();
        Response {
            id: response.id.clone(),
            success: response.success,
            data: response.data.clone(),
            notices: Default::default(),
        }
    }

    /// The call ended without a reply to send.
    async fn ended_silently(&mut self) {
        let done = within(self.replies.recv()).await.expect("the call ended");
        assert!(done.text_for_test().is_none());
    }
}

impl Fixture {
    fn new(name: &str) -> Self {
        crate::local_secret::approval::install_shell_provider();
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        let session = format!("sudo-{name}-{number}");
        let (dir, root) = test_root(&session);
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&storage).unwrap();
        std::fs::create_dir_all(root.as_path().join("folder")).unwrap();
        let ctx = test_ctx();
        ctx.app().open_db(&storage.join("aft.db")).unwrap();
        ctx.update_config(|config| {
            crate::local_secret::setting::enable_for_test(config);
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(storage.clone());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let stamp: ScopeStamp = serde_json::from_value(json!({
            "owner":{"kind":"reserved", "module_id":aft_base::prefrontal::MODULE_ID}, "kind":"head",
            "ref":session, "scope_epoch":1, "owner_authorized":true,
            "attributes":{"agent_id":session},
        }))
        .unwrap();
        crate::local_secret::authorization::isolate_from_runtime_end(&stamp);
        let mut identity = route_identity(&root, &session);
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.scope = Some(stamp.clone());
        data.held_reply = true;

        // Asks for the password the way sudo does and notes each start.
        let executable = dir.path().join("fake-sudo");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf '%s' \"$SUDO_PROMPT\" >&2\nIFS= read -r password\n\
                 printf '%s %s\\n' \"$password\" \"$*\" >> '{}'\necho command ran\n",
                dir.path().join("starts").display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();

        let person = Arc::new(Person::default());
        let trusted = Arc::new(AtomicBool::new(true));
        let (lost, lost_seen) = tokio::sync::watch::channel(false);
        let installed = fakes::install(
            &session,
            FakeSudo {
                executable,
                trusted: trusted.clone(),
                consent: person.clone(),
                vault: person.vault.clone(),
                lost: lost_seen,
            },
        );
        Self {
            dir,
            ctx,
            executor,
            metrics: Arc::new(DispatchPathMetrics::new()),
            identity,
            stamp,
            person,
            trusted,
            lost,
            connection: PersistentCancelSignal::new(),
            drain: Default::default(),
            startup_clock: Box::leak(Box::default()),
            _fakes: installed,
        }
    }

    fn submit(&self, arguments: Value) -> Call {
        self.submit_keyed(arguments, None)
    }

    fn submit_keyed(&self, arguments: Value, call_key: Option<String>) -> Call {
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        // A route of its own, because closing a route is process-wide state.
        let route = route_key(u16::try_from(20_000 + number % 40_000).unwrap(), 1);
        let (replies_tx, replies) = mpsc::channel(8);
        let (touch, _) = mpsc::channel(8);
        let _identity =
            crate::subc::secret_consent::SecretIdentityGuard::install(self.identity.clone());
        let _route =
            crate::access_policy::ask_route_guard(Some(access_grants::ask_route(&self.identity)));
        submit_deferred_bash(
            false,
            &self.executor,
            &replies_tx,
            &touch,
            &self.metrics,
            |request, ctx| crate::commands::bash::handle(&request, ctx),
            self.identity.root.clone(),
            self.identity.project_root.clone(),
            self.identity.session.clone(),
            format!("sudo-call-{number}"),
            route,
            number,
            control_flags(),
            PROTOCOL_VERSION,
            arguments,
            Default::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: self.identity.scope.clone(),
                late_results: false,
                ledger_carrier: None,
                connection: self.connection.clone(),
                route: PersistentCancelSignal::new(),
                drain: self.drain.clone(),
            },
            BindTrust::FirstParty,
            self.identity.spawn_principal.clone(),
            None,
            call_key,
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            crate::subc::remote_policy::RemoteSource::None,
            crate::blocking_wait::ReplyBudget::new(Instant::now(), None)
                .with_suspend_clock(self.startup_clock),
        );
        Call {
            replies,
            route,
            corr: number,
        }
    }

    fn arguments() -> Value {
        json!({
            "command":"sudo touch marker", "workdir":"folder", "wait":true,
            "sudo":{"purpose":"Test the card", "expects":"A marker", "undoable":"yes"},
        })
    }

    /// Submit a sudo command and wait until its card is on the person's screen.
    async fn ask(&self) -> Call {
        self.ask_arguments(Self::arguments()).await
    }

    async fn ask_arguments(&self, arguments: Value) -> Call {
        let before = self.person.filed_count();
        let mut call = self.submit(arguments);
        tokio::select! {
            () = self.person.wait_filed(before + 1) => {}
            reply = call.reply() => panic!("no card was filed: {reply:?}"),
        }
        call
    }

    /// One line for each start: the password it read and its arguments.
    fn starts(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("starts"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The card is gone, its password was never taken, and an answer that
    /// comes now changes nothing.
    async fn assert_withdrawn_unanswered(&self) {
        self.person.wait_withdrawn().await;
        assert!(!self.person.state(|card| card.taken));
        assert!(!self.person.approve());
        // Longer than the broker's poll and the held call's signal poll.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!self.person.state(|card| card.taken));
        assert!(self.starts().is_empty());
        assert_eq!(unused_approvals(&self.identity.session), 0);
    }
}

fn started_once() -> Vec<String> {
    vec![format!("{PASSWORD} -S -k -- touch marker")]
}

/// Move the tokio clock and the startup clock by a minute while the card is
/// open. The tokio clock runs again before the answer: with it paused, tokio
/// would skip to the approved command's startup deadline whenever the test
/// itself has nothing to do.
async fn a_minute_passes(f: &Fixture) {
    tokio::time::pause();
    for _ in 0..12 {
        f.startup_clock.fetch_add(5_000, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    tokio::time::resume();
    // Let whatever became due answer the call.
    tokio::time::sleep(SIGNAL_POLL * 2).await;
}

#[tokio::test]
async fn an_answer_after_a_minute_starts_the_command_once() {
    let f = Fixture::new("minute");
    let mut call = f.ask().await;
    assert!(f.starts().is_empty());
    a_minute_passes(&f).await;
    assert!(call.replies.try_recv().is_err(), "the call still waits");
    assert!(f.person.approve());
    let reply = call.reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(reply.data["exit_code"], 0, "{reply:?}");
    assert_eq!(f.starts(), started_once());
    assert_eq!(f.person.filed_count(), 1);
    assert_eq!(unused_approvals(&f.identity.session), 0);
}

#[tokio::test]
async fn a_vault_card_waits_the_same_way_and_the_command_gets_the_stored_password() {
    let f = Fixture::new("vault");
    f.person
        .vault
        .deposit(Record::Sudo {
            target: SudoTarget {
                user: "root".into(),
            },
            password: Material::new(PASSWORD.into()),
        })
        .unwrap();
    let mut call = f.ask().await;
    assert_eq!(
        f.person.state(|card| card.params["kind"].clone()),
        "secret_use"
    );
    a_minute_passes(&f).await;
    assert!(call.replies.try_recv().is_err(), "the call still waits");
    assert!(f.person.approve());
    let reply = call.reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(f.starts(), started_once());

    // The card of a call that ended first stays open. A late yes takes no
    // password and starts nothing by itself: it counts for the next identical
    // command, once.
    let mut call = f.ask().await;
    assert!(f
        .metrics
        .held_bash_calls
        .request_cancel(call.route, call.corr));
    call.ended_silently().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!f.person.state(|card| card.withdrawn));
    assert!(f.person.approve());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!f.person.state(|card| card.taken));
    assert_eq!(f.starts(), started_once());
    assert_eq!(unused_approvals(&f.identity.session), 0);
    let cards = f.person.filed_count();
    let reply = f.submit(Fixture::arguments()).reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(f.starts().len(), 2);
    assert_eq!(f.person.filed_count(), cards, "the late yes was enough");
}

#[tokio::test]
async fn a_cancelled_call_withdraws_its_card_and_takes_no_password() {
    let f = Fixture::new("cancel");
    let mut call = f.ask().await;
    assert!(f
        .metrics
        .held_bash_calls
        .request_cancel(call.route, call.corr));
    call.ended_silently().await;
    f.assert_withdrawn_unanswered().await;
}

#[tokio::test]
async fn stop_withdraws_the_card_and_takes_no_password() {
    let f = Fixture::new("stop");
    let mut call = f.ask().await;
    let session = crate::subc::stop_session::key_for_route(&f.identity).unwrap();
    let stopped = f.metrics.held_bash_calls.stop_approvals(&session);
    assert_eq!(stopped.len(), 1);
    call.ended_silently().await;
    f.assert_withdrawn_unanswered().await;
    let registry = f.ctx.bash_background();
    assert!(
        registry.list(0).is_empty(),
        "the command never reached launch"
    );
    assert!(!registry.has_completions_for_session(Some(&f.identity.session)));
}

#[tokio::test]
async fn the_end_of_the_scope_withdraws_the_card_and_takes_no_password() {
    let f = Fixture::new("scope");
    let mut call = f.ask().await;
    crate::local_secret::authorization::revoke(&f.stamp);
    let reply = call.reply().await;
    assert_eq!(
        reply.data["message"],
        "The Fonso or worker that asked has ended, so the command did not run.",
        "{reply:?}"
    );
    f.assert_withdrawn_unanswered().await;
}

#[tokio::test]
async fn a_closed_route_withdraws_the_card_and_the_call_that_comes_back_asks_again() {
    let f = Fixture::new("route");
    let mut call = f.ask().await;
    note_route_closed(call.route);
    call.ended_silently().await;
    f.assert_withdrawn_unanswered().await;

    let mut again = f.ask().await;
    assert_eq!(f.person.filed_count(), 2);
    assert!(f.person.approve());
    let reply = again.reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(f.starts(), started_once());
}

/// A route with reply custody can close and come back while the call goes on.
/// The call that comes back carries the same key: the ledger attaches it to the
/// waiting one, so it neither files a second card nor starts a second process.
#[tokio::test]
async fn a_held_call_keeps_its_one_card_while_its_route_is_gone() {
    use crate::db::call_ledger::{admit, Admission, State};
    let mut f = Fixture::new("custody");
    f.identity = f.identity.clone().with_reply_custody(true);
    let key = crate::subc::tool_provider::LedgerEdge::key(&f.identity, "sudo-key");
    let db = f.ctx.db().unwrap();
    let resend = || {
        admit(
            &db.lock().unwrap(),
            &key,
            "digest",
            None,
            State::DispatchStarted,
        )
    };
    assert!(matches!(resend().unwrap(), Admission::New));
    let mut call = f.submit_keyed(Fixture::arguments(), Some("sudo-key".into()));
    f.person.wait_filed(1).await;
    // The held reply that tells the runner to keep waiting.
    call.ended_silently().await;
    note_route_closed(call.route);
    assert!(matches!(resend().unwrap(), Admission::Repeat(_)));
    tokio::time::sleep(SIGNAL_POLL * 3).await;
    assert!(!f.person.state(|card| card.withdrawn));
    assert!(f.person.approve());
    let reply = call.reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(f.starts(), started_once());
    assert_eq!(f.person.filed_count(), 1);
}

#[tokio::test]
async fn a_cancel_between_the_answer_and_the_start_starts_nothing() {
    let f = Fixture::new("queued");
    let mut call = f.ask().await;
    // Another change of the project runs, so the approved command must queue.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let _busy = f.executor.submit_async(
        f.identity.root.clone(),
        Lane::Mutating,
        "busy".into(),
        Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = released.recv_timeout(REPLY);
            Response::success("busy", json!({}))
        }),
    );
    within(entered).await.unwrap();
    assert!(f.person.approve());
    within(async {
        while unused_approvals(&f.identity.session) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(f
        .metrics
        .held_bash_calls
        .request_cancel(call.route, call.corr));
    // The cancel must win while the command is still queued.
    tokio::time::sleep(SIGNAL_POLL * 2).await;
    release.send(()).unwrap();
    within(call.replies.recv()).await.expect("the call ended");
    f.person.wait_withdrawn().await;
    tokio::time::sleep(SIGNAL_POLL * 2).await;
    assert!(f.starts().is_empty());
    assert_eq!(unused_approvals(&f.identity.session), 0);
}

#[tokio::test]
async fn an_answer_that_races_with_the_withdrawal_starts_the_command_once_or_never() {
    let f = Fixture::new("race");
    let mut started = 0;
    // Spread the cancel over the whole way from the answer to the start.
    for round in 0..24u64 {
        let mut call = f.ask().await;
        let person = f.person.clone();
        let answering = std::thread::spawn(move || person.approve());
        tokio::time::sleep(Duration::from_millis(round * 8)).await;
        f.metrics
            .held_bash_calls
            .request_cancel(call.route, call.corr);
        within(call.replies.recv()).await.expect("the call ended");
        let answered = answering.join().unwrap();
        wait_all_finished(&f).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let starts = f.starts().len();
        assert!(
            starts - started <= 1,
            "round {round} started its command {} times",
            starts - started
        );
        assert!(
            answered || starts == started,
            "round {round} started without an answer"
        );
        started = starts;
        assert_eq!(unused_approvals(&f.identity.session), 0);
    }
    assert_eq!(f.person.filed_count(), 24);
}

/// Wait until no command of the fixture's project runs any more.
async fn wait_all_finished(f: &Fixture) {
    within(async {
        while f
            .ctx
            .bash_background()
            .list(0)
            .iter()
            .any(|task| !task.info.status.is_terminal())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn other_commands_of_the_project_start_while_a_card_is_open() {
    let f = Fixture::new("others");
    let mut waiting = f.ask().await;
    check_project_progress(&f, &mut waiting).await;
    assert!(f.person.approve());
    let reply = waiting.reply().await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(f.starts(), started_once());
}

async fn check_project_progress(f: &Fixture, waiting: &mut Call) {
    let edit = f.identity.project_root.join("edit-while-waiting");
    let edit_in_lane = edit.clone();
    let reply = f.executor.submit_async(
        f.identity.root.clone(),
        crate::executor::Lane::Mutating,
        "edit-while-waiting".into(),
        Box::new(move |_| {
            std::fs::write(&edit_in_lane, "the edit ran").unwrap();
            Response::success("edit-while-waiting", json!({}))
        }),
    );
    let response = within(reply).await.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(std::fs::read_to_string(edit).unwrap(), "the edit ran");
    for _ in 0..3 {
        let mut other = f.submit(json!({"command":"printf other-command", "wait":true}));
        let reply = other.reply().await;
        assert!(reply.success, "{reply:?}");
        assert_eq!(reply.data["exit_code"], 0, "{reply:?}");
    }
    assert!(
        waiting.replies.try_recv().is_err(),
        "the card is still open"
    );
    // The project's executor has nothing of the waiting call to do.
    within(async {
        while f.executor.try_actor_is_idle(&f.identity.root) != Some(true) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "program_input_tests.rs"]
mod program_input;

#[tokio::test]
async fn a_restart_while_a_card_is_open_leaves_nothing_usable() {
    // The daemon announces the restart before it closes the connection.
    let f = Fixture::new("drain");
    let mut call = f.ask().await;
    f.drain.begin(Instant::now() + Duration::from_secs(60));
    call.ended_silently().await;
    f.assert_withdrawn_unanswered().await;

    // The connection drops without a notice.
    let f = Fixture::new("connection");
    let mut call = f.ask().await;
    f.connection.cancel();
    call.ended_silently().await;
    f.assert_withdrawn_unanswered().await;

    // The module's runtime ends while the card is open.
    let f = Fixture::new("runtime");
    let mut call = f.ask().await;
    f.lost.send_replace(true);
    let reply = call.reply().await;
    assert_eq!(reply.data["code"], "secret_card_lost", "{reply:?}");
    f.assert_withdrawn_unanswered().await;

    // A grant from another process means nothing here: the command asks again.
    let mut arguments = Fixture::arguments();
    arguments["permissions_granted"] = json!([format!("sudo_{:032x}", 7)]);
    let f = Fixture::new("forged");
    let mut call = f.submit(arguments);
    f.person.wait_filed(1).await;
    assert!(call.replies.try_recv().is_err());
    assert!(f.starts().is_empty());
    assert!(f
        .metrics
        .held_bash_calls
        .request_cancel(call.route, call.corr));
    call.ended_silently().await;
}

#[tokio::test]
async fn what_the_person_approved_is_checked_again_right_before_the_start() {
    // Another folder took the approved folder's name while the card was open.
    let f = Fixture::new("folder");
    let mut call = f.ask().await;
    let folder = f.identity.project_root.join("folder");
    std::fs::rename(&folder, f.identity.project_root.join("moved")).unwrap();
    std::fs::create_dir(&folder).unwrap();
    assert!(f.person.approve());
    let reply = call.reply().await;
    assert_eq!(
        reply.data["message"],
        "The command or its folder changed after the approval, so the command did not run; run the command again.",
        "{reply:?}"
    );
    f.person.wait_withdrawn().await;
    assert!(f.starts().is_empty());

    // Somebody other than root could change the sudo program.
    let f = Fixture::new("binary");
    let mut call = f.ask().await;
    f.trusted.store(false, Ordering::SeqCst);
    assert!(f.person.approve());
    let reply = call.reply().await;
    assert_eq!(reply.data["code"], "sudo_binary_untrusted", "{reply:?}");
    f.person.wait_withdrawn().await;
    assert!(f.starts().is_empty());
    assert_eq!(unused_approvals(&f.identity.session), 0);
}

#[tokio::test]
async fn a_sudo_command_on_a_route_without_an_agent_keeps_its_refusal() {
    let mut f = Fixture::new("plugin");
    Arc::get_mut(&mut f.identity.0).unwrap().scope = None;
    let reply = f.submit(Fixture::arguments()).reply().await;
    assert_eq!(reply.data["code"], "sudo_not_available_here", "{reply:?}");
    assert_eq!(f.person.filed_count(), 0);
}

#[tokio::test]
async fn a_declined_card_starts_nothing_and_keeps_its_refusal() {
    let f = Fixture::new("declined");
    let mut call = f.ask().await;
    f.person.cards.lock().unwrap()[0].answer = Some(json!({
        "kind":"consent", "state":"answered", "elicitation_id":"el_1", "round":0,
        "answered_choice_id":"decline",
    }));
    let reply = call.reply().await;
    assert_eq!(
        reply.data["message"], "The user declined the sudo request; the command did not run.",
        "{reply:?}"
    );
    assert!(reply.data.get("sudo_approval").is_none());
    assert!(f.starts().is_empty());
}
