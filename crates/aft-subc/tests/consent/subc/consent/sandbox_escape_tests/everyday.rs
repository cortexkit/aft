//! While Approvals lists `card-check-setting/v1` it decides which everyday
//! cards need a check, and AFT only marks them.

use super::program_approvals::{held, late, program};
use super::*;
use aft_subc::testing::consent::presence;
use std::collections::VecDeque;

/// Approvals with the capability switched on and off. A mark sent while it is
/// not listed fails the test, as the real service would refuse the filing.
pub(super) struct Approvals {
    legacy: SharedFake,
    listed: AtomicBool,
    /// Answers to the next questions about the capability, before `listed`.
    pub(super) next_answers: StdMutex<VecDeque<bool>>,
    last_answer: AtomicBool,
    pub(super) sent: StdMutex<Vec<Value>>,
}

impl Approvals {
    pub(super) fn install(f: &Fixture, listed: bool) -> Arc<Self> {
        let approvals = Arc::new(Self {
            legacy: SharedFake(Arc::clone(&f.fake)),
            listed: AtomicBool::new(listed),
            next_answers: StdMutex::default(),
            last_answer: AtomicBool::new(listed),
            sent: StdMutex::default(),
        });
        install_test_transport(Some(approvals.clone()));
        approvals
    }

    async fn card(&self, index: usize) -> Value {
        wait_for(|| self.sent.lock().unwrap().len() > index).await;
        self.sent.lock().unwrap()[index].clone()
    }
}

impl ConsentTransport for Approvals {
    fn supports_card_presence(&self, _: Duration) -> presence::CapabilityFuture {
        Box::pin(async { true })
    }

    fn owns_card_check_setting(&self, _: Duration) -> presence::CapabilityFuture {
        let listed = self
            .next_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.listed.load(Ordering::SeqCst));
        self.last_answer.store(listed, Ordering::SeqCst);
        Box::pin(async move { listed })
    }

    fn call(&self, mut call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.request" {
            assert!(
                call.params.get("everyday").is_none() || self.last_answer.load(Ordering::SeqCst),
                "the mark was sent to a service that doesn't know it"
            );
            self.sent.lock().unwrap().push(call.params.clone());
            // The older fake decodes the unchanged part of the body.
            let fields = call.params.as_object_mut().unwrap();
            fields.remove("everyday");
            fields.remove("require_presence");
        }
        self.legacy.call(call)
    }
}

/// The body of a filing as sent, for each combination of the two members.
fn assert_wire(card: &Value, everyday: bool, checked: bool) {
    let everyday = if everyday { r#""everyday":true,"# } else { "" };
    let presence = if checked {
        r#""require_presence":true,"#
    } else {
        ""
    };
    let params = if card["kind"] == "sandbox_escape" {
        let fields = &card["sandbox_escape"];
        format!(
            r#"{everyday}"kind":"sandbox_escape",{presence}"sandbox_escape":{{"background":false,"call_key":{},"command":{},"cwd":{},"escapes_level":"strict","expires_in_ms":600000,"reason":"Read this file with the person's login.","shell":"/bin/sh"}}"#,
            fields["call_key"], fields["command"], fields["cwd"],
        )
    } else if card["operation"] == "exec" {
        format!(
            r#""args_hash":{},"call_key":{},"command":{},{everyday}"kind":"tool_permission","operation":"exec","paths":{},"pattern":{},"reason":"bash command requires permission",{presence}"tool":"bash""#,
            card["args_hash"], card["call_key"], card["command"], card["paths"], card["pattern"],
        )
    } else {
        format!(
            r#""args_hash":{},"call_key":{},{everyday}"head_policy":"allow","kind":"tool_permission","operation":"read","paths":{},"pattern":{},"reason":{},{presence}"tool":"read""#,
            card["args_hash"], card["call_key"], card["paths"], card["pattern"], card["reason"],
        )
    };
    assert_eq!(
        String::from_utf8(encode("consent.request", card).unwrap()).unwrap(),
        format!(r#"{{"method":"consent.request","params":{{{params}}}}}"#)
    );
}

fn deny(f: &Fixture, card: &Value) {
    f.fake.answer(
        card["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"deny", "answered_by":"user"}),
    );
}

/// Whether Approvals has the setting, and AFT's own key.
const WORLDS: [(bool, CardCheck); 4] = [
    (false, CardCheck::Tap),
    (true, CardCheck::Tap),
    (true, CardCheck::TapAndCheck),
    (false, CardCheck::TapAndCheck),
];

#[tokio::test]
async fn card_check_file_and_shell_cards_carry_the_mark_only_while_listed() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    for (listed, check) in WORLDS {
        let checked = check == CardCheck::TapAndCheck;
        let f = fixture(FakeCingulate::up());
        f.ctx.update_config(|config| {
            config.approvals.card_check = check;
            config.sandbox.profile.head = SandboxMode::Off;
            config.bash_permissions = true;
        });
        let approvals = Approvals::install(&f, listed);
        let path = f.head_root.join("shared.txt");
        let file = f.send_read(&f.worker, &path, 1).await;
        let card = approvals.card(0).await;
        assert_wire(&card, listed, checked);
        deny(&f, &card);
        assert_eq!(code(&receive_tool_reply(file).await), "access_declined");

        let run = program(&f, false, "run:everyday-shell");
        let outside = f.dir.path().join("output.txt");
        let command = json!({"command": format!("cd . > '{}'", outside.display())});
        let dispatch = |req: RawRequest, ctx: &AppContext| crate::commands::bash::handle(&req, ctx);
        let mut shell = f.send_tool(&run, "bash", command, 9070, dispatch).await;
        held(&mut shell).await;
        let card = approvals.card(1).await;
        assert_wire(&card, listed, checked);
        let mut reply = json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"});
        if checked {
            reply["presence"] = json!("verified");
        }
        f.fake.answer(card["call_key"].as_str().unwrap(), reply);
        // With the mark alone, Approvals has done any check. AFT needs no proof.
        let result = late(&f, &run, 9070).await;
        assert_ne!(result["isError"], true, "{result}");
        assert!(outside.exists());
    }
}

#[tokio::test]
async fn card_check_escape_cards_carry_the_mark_only_while_listed() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (listed, check) in WORLDS {
        let f = fixture(FakeCingulate::up());
        f.ctx
            .update_config(|config| config.approvals.card_check = check);
        let approvals = Approvals::install(&f, listed);
        let identity = head(&f);
        let (first, args) = request_plan("everyday", "true", &identity.project_root);
        let running = tokio::spawn(run_with_consent(
            held_call(&f, &identity, args),
            (first, String::new()),
            |_, _| -> std::future::Ready<Option<(Response, String)>> {
                panic!("a declined command ran")
            },
        ));
        let card = approvals.card(0).await;
        assert_wire(&card, listed, check == CardCheck::TapAndCheck);
        f.fake.answer(
            card["sandbox_escape"]["call_key"].as_str().unwrap(),
            answer(&card, "answered", Some("decline")),
        );
        let (response, _) = running.await.unwrap().unwrap();
        assert_eq!(response.data["code"], "sandbox_escape_declined");
    }
}

#[tokio::test]
async fn card_check_escape_card_with_a_program_offer_is_everyday_too() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let gate = f.ctx.app().grant_revoke_gate().clone();
    let _running = gate.start_for_test();
    gate.drain_for_test();
    let db = f.ctx.db().unwrap();
    // As in a retried call, every try has a token of its own.
    let prepare = |everyday| {
        let (first, args, _) = always::analyzed_plan(&f, &identity);
        let permission = escape::requested_permission(&first).unwrap();
        let Prep::Ask(prep) = escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            &permission,
            None,
            CardCheck::Tap,
            everyday,
            Some((&f.ctx, true)),
        )
        .unwrap() else {
            panic!("card should file")
        };
        prep
    };
    let unmarked = prepare(false);
    assert!(unmarked.request.get("everyday").is_none());
    assert!(unmarked.request["sandbox_escape"]["always_programs"].is_object());
    // An open card keeps the body it was filed with.
    assert_eq!(prepare(true).request, unmarked.request);

    crate::db::access_asks::discard(&db.lock().unwrap(), &unmarked.key).unwrap();
    let marked = prepare(true);
    let mut expected = unmarked.request.clone();
    expected["everyday"] = json!(true);
    expected["sandbox_escape"]["call_key"] = json!(marked.call_key);
    assert_eq!(marked.request, expected);
    assert_eq!(prepare(true).request, marked.request);

    // A service without the capability gets a new card without the mark.
    let replaced = prepare(false);
    assert_ne!(replaced.call_key, marked.call_key);
    assert!(replaced.request.get("everyday").is_none());
}

#[tokio::test]
async fn card_check_follows_the_capability_between_two_cards() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = fixture(FakeCingulate::up());
    let approvals = Approvals::install(&f, false);
    let shared = f.head_root.join("shared.txt");
    let other = f.head_root.join("other.txt");
    std::fs::write(&other, "more head-owned contents\n").unwrap();

    let first = f.send_read(&f.worker, &shared, 1).await;
    let before = approvals.card(0).await;
    assert_wire(&before, false, false);

    approvals.listed.store(true, Ordering::SeqCst);
    let second = f.send_read(&f.worker, &other, 2).await;
    let marked = approvals.card(1).await;
    assert_wire(&marked, true, false);
    // A retry of an open card repeats its body, whichever way it was filed.
    let first_retry = f.send_read(&f.worker, &shared, 3).await;
    assert_eq!(approvals.card(2).await, before);
    let second_retry = f.send_read(&f.worker, &other, 4).await;
    assert_eq!(approvals.card(3).await, marked);

    approvals.listed.store(false, Ordering::SeqCst);
    let after = f.send_read(&f.worker, &other, 5).await;
    let unmarked = approvals.card(4).await;
    assert_wire(&unmarked, false, false);
    assert_ne!(unmarked["call_key"], marked["call_key"]);

    for card in [&before, &marked, &unmarked] {
        deny(&f, card);
    }
    for reply in [first, first_retry, second, second_retry, after] {
        assert_eq!(code(&receive_tool_reply(reply).await), "access_declined");
    }
}

#[tokio::test]
async fn card_check_capability_lost_while_filing_asks_again_without_the_mark() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = fixture(FakeCingulate::up());
    let approvals = Approvals::install(&f, false);
    // Listed when the card is prepared, gone when it is sent.
    approvals.next_answers.lock().unwrap().push_back(true);
    let reply = f
        .send_read(&f.worker, &f.head_root.join("shared.txt"), 1)
        .await;
    let card = approvals.card(0).await;
    assert_wire(&card, false, false);
    deny(&f, &card);
    assert_eq!(code(&receive_tool_reply(reply).await), "access_declined");
    assert_eq!(approvals.sent.lock().unwrap().len(), 1);
}
