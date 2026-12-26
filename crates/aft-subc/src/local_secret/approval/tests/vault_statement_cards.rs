//! ssh, Git and sudo with a card that AFT files and that shows the vault's
//! statement: such a card outlives its command.

use super::vault_filed_cards::{deliver, deposit};
use super::*;
use crate::subc::{ConsentCall, ConsentFuture};

const PROGRAMS: [Program; 3] = [Program::Ssh, Program::Git, Program::Sudo];
const WAITING: Duration = Duration::from_secs(5);

/// An approval service with one card, which it finds again by the vault's request.
#[derive(Default)]
struct Approvals {
    calls: Mutex<Vec<ConsentCall>>,
    allowed: AtomicBool,
}

impl Approvals {
    fn count(&self, method: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| call.method == method).count()
    }

    fn filed(&self) -> Vec<Value> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| call.method == "consent.request")
            .map(|call| call.params.clone())
            .collect()
    }
}

impl crate::subc::ConsentTransport for Approvals {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        self.calls.lock().unwrap().push(call.clone());
        let allowed = self.allowed.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(match call.method {
                "consent.request" => json!({"elicitation_id":"el_1"}),
                "consent.get" | "consent.await" if allowed => json!({
                    "kind":"secret_use", "state":"answered",
                    "secret_use_answer":{"decision":"allow","duration":"once"}
                }),
                "consent.get" => json!({"kind":"secret_use","state":"pending"}),
                "consent.await" => {
                    let hold = call.params["timeout_ms"].as_u64().unwrap();
                    tokio::time::sleep(Duration::from_millis(hold)).await;
                    json!({"kind":"secret_use","state":"pending"})
                }
                "consent.detach" => {
                    json!({"kind":"secret_use","state":"pending","detached":true})
                }
                "consent.release_inputs" | "consent.withdraw" => json!({}),
                other => panic!("unexpected call: {other}"),
            })
        })
    }

    fn tells_late_answers(&self, _: Duration) -> crate::subc::CapabilityFuture {
        Box::pin(async { true })
    }
}

struct Connected {
    f: Fixture,
    approvals: Arc<Approvals>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Connected {
    fn drop(&mut self) {
        crate::secret::consent::install_transport(None);
    }
}

/// A broker on AFT's real client for the approval service.
fn connected() -> Connected {
    let lock = crate::secret::consent::TEST_TRANSPORT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let approvals = Arc::new(Approvals::default());
    crate::subc::install_secret_transport(approvals.clone());
    ready_without_recovery();
    let mut f = fixture();
    deposit(&f);
    f.vault.card_lifetime(86_400_000);
    let (consent, lost) = production_consent(&f.broker.context).unwrap();
    f.broker.consent = consent;
    f.broker.lost = lost;
    Connected {
        f,
        approvals,
        _lock: lock,
    }
}

#[tokio::test(start_paused = true)]
async fn a_card_outlives_its_command_and_the_same_command_takes_it_over() {
    for program in PROGRAMS {
        let c = connected();
        let first = tokio::time::timeout(WAITING, deliver(&c.f, program)).await;
        assert!(
            first.is_err(),
            "the command ended before the person answered"
        );
        tokio::time::sleep(Duration::from_secs(12 * 3_600)).await;
        assert_eq!(c.approvals.count("consent.detach"), 1, "{program:?}");
        assert_eq!(c.approvals.count("consent.withdraw"), 0, "{program:?}");
        assert!(
            cards::pending(&c.f.broker.db.lock().unwrap())
                .unwrap()
                .is_empty(),
            "AFT's next start must not withdraw the card"
        );

        let (delivered, ()) = tokio::join!(deliver(&c.f, program), async {
            tokio::time::sleep(WAITING).await;
            let open = c.f.vault.open_requests();
            assert_eq!(
                open.len(),
                1,
                "{program:?}: the vault still has the request"
            );
            c.f.vault.approve(&open[0], VaultDuration::Once).unwrap();
            c.approvals.allowed.store(true, Ordering::SeqCst);
        });
        assert!(delivered.is_ok(), "{program:?}: {delivered:?}");
        let filed = c.approvals.filed();
        assert!(filed.len() > 1);
        assert!(
            filed.iter().all(|card| *card == filed[0]),
            "every filing names the same request, so there is one card"
        );
        assert_eq!(c.approvals.count("consent.withdraw"), 0, "{program:?}");
    }
}

/// The vault gives a card a day only because of this name, and it gives the same
/// request again for that day. So the name must go if AFT ever ends an open card
/// early again, or a repeat after AFT's start asks for another card.
#[tokio::test(start_paused = true)]
async fn aft_declares_day_long_cards_and_keeps_them_open_over_its_own_restart() {
    let listed = crate::subc::build_manifest_for_test()
        .capabilities
        .unwrap()
        .provides
        .contains(&"secret-card-day/v1".to_owned());
    let c = connected();
    let context = &c.f.broker.context;
    let request = SecretConsentRequest {
        scope: SecretScope::from_stamp(&context.stamp),
        project_root: context.project_root.clone(),
        session: context.session.clone(),
        label: "key".into(),
        request_id: "01HF7YAT000000000000000001".into(),
        statement_b64url: "c3RhdGVtZW50".into(),
        expires_at_ms: Some(crate::secret::vault::now_ms() + 86_400_000),
    };
    let ask = || crate::secret::consent::wait_consent(request.clone());
    assert!(tokio::time::timeout(WAITING, ask()).await.is_err());
    tokio::time::sleep(Duration::from_secs(20 * 3_600)).await;
    crate::secret::consent::shutdown().await;
    let kept_open =
        c.approvals.count("consent.withdraw") == 0 && c.approvals.count("consent.detach") == 1;

    crate::subc::install_secret_transport(c.approvals.clone());
    c.approvals.allowed.store(true, Ordering::SeqCst);
    let answered = ask().await == crate::secret::ConsentOutcome::Answered
        || ask().await == crate::secret::ConsentOutcome::AnsweredOnce;
    let filed = c.approvals.filed();
    let same_card = filed.len() == 2 && filed[0] == filed[1];

    assert!(listed);
    assert_eq!((kept_open, same_card, answered), (true, true, true));
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_chat_withdraws_a_card_that_its_command_left_open() {
    let c = connected();
    let first = tokio::time::timeout(WAITING, deliver(&c.f, Program::Ssh)).await;
    assert!(first.is_err());
    tokio::time::sleep(WAITING).await;
    assert_eq!(c.approvals.count("consent.withdraw"), 0);
    crate::secret::consent::revoke_scope(&c.f.broker.context.stamp);
    tokio::time::sleep(WAITING).await;
    assert_eq!(c.approvals.count("consent.withdraw"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_of_aft_leaves_the_card_open_and_says_so() {
    for program in PROGRAMS {
        let f = fixture();
        deposit(&f);
        *f.cards.mode.lock().unwrap() = "hold".into();
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(WAITING).await;
            f.lost.send_replace(true);
        });
        assert_eq!(
            delivered.err(),
            Some(nothing(program, NothingGiven::WaitInterrupted))
        );
        assert!(f.cards.withdrawals.lock().unwrap().is_empty());
        assert!(cards::pending(&f.broker.db.lock().unwrap())
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn an_approval_for_sudo_counts_for_ten_minutes_although_its_card_is_open_for_a_day() {
    let start = now_ms();
    for (passed, usable) in [(599_000, true), (600_000, false)] {
        let f = fixture();
        deposit_sudo(&f);
        f.vault.card_lifetime(86_400_000);
        let clock = Arc::new(AtomicI64::new(start));
        TEST_CLOCK
            .scope(clock.clone(), async {
                let mut approved = f.broker.sudo(sudo()).await.unwrap();
                assert!(
                    approved.test_state().0.is_none(),
                    "nothing is fetched before the command needs it"
                );
                approved.spawn_sudo(|| ()).await.unwrap();
                clock.store(start + passed, Ordering::SeqCst);
                let delivered = approved.deliver(|value| value.expose().to_vec()).await;
                assert_eq!(delivered.is_ok(), usable, "{passed}: {delivered:?}");
            })
            .await;
    }
}

#[tokio::test]
async fn too_many_open_questions_get_a_sentence_of_their_own() {
    for program in PROGRAMS {
        let f = fixture();
        deposit(&f);
        f.vault
            .reply_once(json!({"result":{"error":{"code":"pending_limit","class":"transient"}}}));
        let refusal = deliver(&f, program).await.unwrap_err();
        assert_eq!(refusal, nothing(program, NothingGiven::TooManyOpen));
    }
}
