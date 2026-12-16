use super::program_approvals::{held, late, program};
use super::*;
use aft_base::config::CardCheck;
use std::sync::atomic::AtomicUsize;

struct Cards {
    legacy: SharedFake,
    advertised: bool,
    refuses: bool,
    checks: AtomicUsize,
    bodies: StdMutex<Vec<Value>>,
}

impl Cards {
    fn install(f: &Fixture, advertised: bool, refuses: bool) -> Arc<Self> {
        let cards = Arc::new(Self {
            legacy: SharedFake(Arc::clone(&f.fake)),
            advertised,
            refuses,
            checks: AtomicUsize::new(0),
            bodies: StdMutex::new(Vec::new()),
        });
        install_test_transport(Some(cards.clone()));
        cards
    }

    async fn request(&self, index: usize) -> Value {
        wait_for(|| self.bodies.lock().unwrap().len() > index).await;
        self.bodies.lock().unwrap()[index].clone()
    }
}

impl ConsentTransport for Cards {
    fn supports_card_presence(&self, _: Duration) -> presence::CapabilityFuture {
        self.checks.fetch_add(1, Ordering::SeqCst);
        let advertised = self.advertised;
        Box::pin(async move { advertised })
    }

    fn call(&self, mut call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.request" {
            self.bodies.lock().unwrap().push(call.params.clone());
            if presence::required(&call.params) {
                assert!(self.advertised);
                assert!(self.checks.load(Ordering::SeqCst) > 0);
                if self.refuses {
                    return Box::pin(async {
                        Err(fake_refusal("elicitation_invalid_request", "refused check"))
                    });
                }
                // The older fake decodes the unchanged part of the body.
                call.params
                    .as_object_mut()
                    .unwrap()
                    .remove("require_presence");
            }
        }
        self.legacy.call(call)
    }
}

fn answer_card(f: &Fixture, body: &Value, outcome: &str, verified: bool) {
    let mut reply = json!({"state":"settled", "outcome":outcome, "answered_by":"user"});
    if verified {
        reply["presence"] = json!("verified");
    }
    f.fake.answer(body["call_key"].as_str().unwrap(), reply);
}

fn bytes(body: &Value) -> Vec<u8> {
    encode("consent.request", body).unwrap()
}

fn tighten_live(f: &Fixture) {
    let before = f.ctx.config_unpinned();
    let mut candidate = (*before).clone();
    candidate.approvals.card_check = CardCheck::TapAndCheck;
    let applied = crate::config_live::apply_live_config(&before, &candidate, &before);
    assert!(applied.applied.contains(&"approvals.card_check"));
    f.ctx.set_config(applied.next);
}

#[tokio::test]
async fn card_check_file_retry_reuses_only_matching_body_and_rejects_old_scope_answer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let cards = Cards::install(&f, true, false);
    let path = f.head_root.join("shared.txt");
    let first = f.send_read(&f.worker, &path, 1).await;
    let old_body = cards.request(0).await;
    assert!(old_body.get("require_presence").is_none());
    let second = f.send_read(&f.worker, &path, 2).await;
    assert_eq!(bytes(&cards.request(1).await), bytes(&old_body));
    assert_eq!(cards.checks.load(Ordering::SeqCst), 0);

    tighten_live(&f);
    let third = f.send_read(&f.worker, &path, 3).await;
    let new_body = cards.request(2).await;
    let wire = String::from_utf8(bytes(&new_body)).unwrap();
    assert!(
        wire.contains("\"require_presence\":true,\"tool\":\"read\""),
        "{wire}"
    );
    assert_eq!(old_body["args_hash"], new_body["args_hash"]);
    assert_ne!(old_body["call_key"], new_body["call_key"]);
    let fourth = f.send_read(&f.worker, &path, 4).await;
    assert_eq!(bytes(&cards.request(3).await), bytes(&new_body));

    answer_card(&f, &old_body, "allow_scope", false);
    for reply in [first, second] {
        let result = receive_tool_reply(reply).await;
        assert!(
            result.to_string().contains(presence::ANSWER_REFUSAL),
            "{result}"
        );
    }
    assert!(f.worker_grants().is_empty());
    assert_eq!(f.asks()[0].request.as_ref(), Some(&new_body));

    answer_card(&f, &new_body, "deny", false);
    for reply in [third, fourth] {
        let result = receive_tool_reply(reply).await;
        assert_eq!(code(&result), "access_declined", "{result}");
        assert!(
            !result.to_string().contains(presence::ANSWER_REFUSAL),
            "{result}"
        );
    }
}

#[tokio::test]
async fn card_check_shell_pending_retry_changes_card_and_old_answer_cannot_run() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = crate::config::SandboxMode::Off;
        cfg.bash_permissions = true;
    });
    let cards = Cards::install(&f, true, false);
    let run = program(&f, false, "run:card-check-shell");
    let outside = f.dir.path().join("output.txt");
    std::fs::write(&outside, "not written").unwrap();
    let command = format!("cd . > '{}'", outside.display());
    let arguments = json!({"command": command});
    let dispatch = |req: RawRequest, ctx: &AppContext| crate::commands::bash::handle(&req, ctx);
    let mut first = f
        .send_tool(&run, "bash", arguments.clone(), 9060, dispatch)
        .await;
    held(&mut first).await;
    let tap = cards.request(0).await;
    let legacy = format!(
        r#"{{"method":"consent.request","params":{{"args_hash":{},"call_key":{},"command":{},"kind":"tool_permission","operation":"exec","paths":{},"pattern":{},"reason":"bash command requires permission","tool":"bash"}}}}"#,
        tap["args_hash"],
        tap["call_key"],
        json!(command),
        json!([run.project_root]),
        json!(command)
    );
    assert_eq!(bytes(&tap), legacy.as_bytes());
    let mut matching = f
        .send_tool(&run, "bash", arguments.clone(), 9062, dispatch)
        .await;
    held(&mut matching).await;
    assert_eq!(bytes(&cards.request(1).await), legacy.as_bytes());

    tighten_live(&f);
    let mut next = f.send_tool(&run, "bash", arguments, 9061, dispatch).await;
    held(&mut next).await;
    let checked = cards.request(2).await;
    assert_eq!(checked["args_hash"], tap["args_hash"]);
    assert_ne!(checked["call_key"], tap["call_key"]);
    let checked_wire = String::from_utf8(bytes(&checked)).unwrap();
    assert!(
        checked_wire.contains(
            r#""reason":"bash command requires permission","require_presence":true,"tool":"bash""#
        ),
        "{checked_wire}"
    );

    answer_card(&f, &tap, "allow_scope", false);
    let refused = late(&f, &run, 9060).await;
    assert!(
        refused.to_string().contains(presence::ANSWER_REFUSAL),
        "{refused}"
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "not written");
    let retry_refused = late(&f, &run, 9062).await;
    assert!(
        retry_refused.to_string().contains(presence::ANSWER_REFUSAL),
        "{retry_refused}"
    );

    answer_card(&f, &checked, "allow_once", true);
    let approved = late(&f, &run, 9061).await;
    assert_ne!(approved["isError"], true, "{approved}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "");
}

#[tokio::test]
async fn card_check_unsupported_or_refused_filing_never_sends_a_tap_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    for advertised in [false, true] {
        let f = fixture(FakeCingulate::up());
        f.ctx
            .update_config(|cfg| cfg.approvals.card_check = CardCheck::TapAndCheck);
        let cards = Cards::install(&f, advertised, true);
        let result = f.read(&f.worker, &f.head_root.join("shared.txt"), 7).await;
        assert_eq!(code(&result), "access_unavailable", "{result}");
        assert!(
            result.to_string().contains(presence::FILING_REFUSAL),
            "{result}"
        );
        assert_eq!(cards.checks.load(Ordering::SeqCst), 1);
        let bodies = cards.bodies.lock().unwrap();
        assert_eq!(bodies.len(), usize::from(advertised));
        assert!(bodies.iter().all(presence::required));
    }
}
