//! Cards that an earlier version filed with `require_presence`, before the
//! check became Approvals' decision. They keep their rule until they end.
use super::*;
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

/// Turn the saved card of `key` into one that an earlier version filed under
/// its own setting to verify the person.
pub(super) fn demand_check(f: &Fixture, key: &AskKey) {
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let mut row = asks::get(&conn, key).unwrap().expect("saved card");
    let request = row.request.as_mut().unwrap();
    request["require_presence"] = json!(true);
    let changed = conn
        .execute(
            "UPDATE access_asks SET request=?1 WHERE call_key=?2",
            [&request.to_string(), row.call_key.as_ref().unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

/// File a card, leave it open and save the old rule with it.
async fn old_card(f: &Fixture, cards: &Cards) -> Value {
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let path = f.head_root.join("shared.txt");
    let pending = f.read(&f.worker, &path, 1).await;
    assert_eq!(code(&pending), "access_pending", "{pending}");
    let card = cards.request(0).await;
    assert!(card.get("require_presence").is_none());
    demand_check(f, &f.asks()[0].key);
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    card
}

#[tokio::test]
async fn card_check_saved_card_still_demands_verified_presence() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    for (outcome, verified) in [
        ("allow_scope", false),
        ("allow_scope", true),
        ("deny", false),
    ] {
        let f = fixture(FakeCingulate::up());
        let cards = Cards::install(&f, true, false);
        let mut expected = old_card(&f, &cards).await;
        expected["require_presence"] = json!(true);
        let path = f.head_root.join("shared.txt");
        let retry = f.send_read(&f.worker, &path, 2).await;
        assert_eq!(cards.request(1).await, expected);
        let mut reply = json!({"state":"settled", "outcome":outcome, "answered_by":"user"});
        if verified {
            reply["presence"] = json!("verified");
        }
        f.fake.answer(expected["call_key"].as_str().unwrap(), reply);
        let result = receive_tool_reply(retry).await;
        if verified {
            assert!(text(&result).contains("head-owned contents"), "{result}");
        } else {
            assert_eq!(code(&result), "access_declined", "{result}");
            assert_eq!(
                result.to_string().contains(presence::ANSWER_REFUSAL),
                outcome != "deny",
                "{result}"
            );
        }
        assert_eq!(f.worker_grants().is_empty(), !verified);

        // The rule ends with the card. The next one goes out without it.
        if !verified {
            let next = f.send_read(&f.worker, &path, 3).await;
            let card = cards.request(2).await;
            assert!(card.get("require_presence").is_none(), "{card}");
            assert_ne!(card["call_key"], expected["call_key"]);
            f.fake.answer(
                card["call_key"].as_str().unwrap(),
                json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
            );
            let result = receive_tool_reply(next).await;
            assert!(text(&result).contains("head-owned contents"), "{result}");
        }
    }
}

#[tokio::test]
async fn card_check_unsupported_or_refused_filing_never_sends_a_tap_card() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport = TestTransportGuard::lock().await;
    for advertised in [false, true] {
        let f = fixture(FakeCingulate::up());
        let cards = Cards::install(&f, advertised, true);
        old_card(&f, &cards).await;
        let result = f.read(&f.worker, &f.head_root.join("shared.txt"), 7).await;
        assert_eq!(code(&result), "access_unavailable", "{result}");
        assert!(
            result.to_string().contains(presence::FILING_REFUSAL),
            "{result}"
        );
        assert_eq!(cards.checks.load(Ordering::SeqCst), 1);
        let bodies = cards.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1 + usize::from(advertised));
        assert!(bodies[1..].iter().all(presence::required));
    }
}
