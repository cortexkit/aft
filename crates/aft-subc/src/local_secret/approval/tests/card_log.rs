//! The log line for each way in which an asked card gives the command nothing.

use super::*;
use crate::logging::capture_log_lines;
use crate::subc::ConsentError;

const PROGRAMS: [Program; 3] = [Program::Sudo, Program::Ssh, Program::Git];

type Reply = std::result::Result<Zeroizing<Vec<u8>>, String>;

fn logged<R, F: Future<Output = R>>(run: impl FnOnce() -> F) -> (R, Vec<String>) {
    capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run())
    })
}

/// Asks as the command does, up to the point where it would hold the secret.
async fn ask(f: &Fixture, program: Program) -> Result<()> {
    match program {
        Program::Sudo => hand_over(f.broker.sudo(sudo()).await?).await,
        Program::Ssh => hand_over(f.broker.ssh_sign(ssh()).await?).await,
        Program::Git => match f.broker.git(git()).await? {
            Some(approved) => hand_over(approved).await,
            None => Ok(()),
        },
    }
}

async fn hand_over<T>(approved: Approved<T>) -> Result<()> {
    let log = approved.card_log();
    approved.deliver(drop).await?;
    log.delivered();
    Ok(())
}

fn asked(program: Program, prepare: impl FnOnce(&mut Fixture)) -> (Result<()>, Vec<String>) {
    logged(|| async move {
        let mut f = fixture();
        prepare(&mut f);
        ask(&f, program).await
    })
}

fn cards(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|line| line.contains("approval card gave nothing"))
        .collect()
}

fn assert_line(lines: &[String], program: Program, reason: &str, code: &str, request: &str) {
    let expected = format!(
        "INFO approval card gave nothing: reason={reason} code={code} kind={} request_id={request} task_id=bash-fake",
        program.as_str()
    );
    assert_eq!(cards(lines), [&expected]);
    for line in lines {
        for secret in [
            "fake-password",
            "fake-token",
            "fake-user",
            "invented-sudo-password",
            "signature",
            "alice",
            "example.test",
            "org/repo",
            "fake-computer",
        ] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}

/// The fake approval service with its record changed on the way to AFT.
struct Changed(Arc<Cards>, fn(&mut Value));
impl Consent for Changed {
    fn request<'a>(
        &'a self,
        params: Value,
        key: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String> {
        self.0.request(params, key)
    }
    fn read<'a>(&'a self, id: &'a str, first: bool, log: &'a CardLog) -> ApprovalFuture<'a, Value> {
        Box::pin(async move {
            let mut record = self.0.read(id, first, log).await?;
            (self.1)(&mut record);
            Ok(record)
        })
    }
    fn withdraw<'a>(
        &'a self,
        card: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
        self.0.withdraw(card)
    }
}

/// Replaces the fake service with AFT's real client for it.
fn service(f: &mut Fixture, answers: Vec<std::result::Result<Value, ConsentError>>) {
    let transport = Arc::new(ScriptedTransport {
        answers: Mutex::new(answers.into()),
        calls: AtomicUsize::new(0),
    });
    let context = context();
    let typed_context = crate::subc::SealedTextConsentContext {
        scope: SecretScope::from_stamp(&context.stamp),
        project_root: context.project_root.clone(),
        session: context.session.clone(),
    };
    f.broker.consent = Arc::new(ProductionConsent {
        runtime: tokio::runtime::Handle::current(),
        typed: crate::subc::SealedTextConsent::with_test_transport(
            typed_context,
            transport.clone(),
        ),
        transport,
        context,
        ready: tokio::sync::watch::channel(true).1,
        lost: tokio::sync::watch::channel(false).0,
    });
}

/// The vault asks for approval, then answers the approved request with `reply`.
struct AfterApproval {
    vault: Arc<StrictVault>,
    calls: AtomicUsize,
    reply: fn() -> Reply,
}
impl AfterApproval {
    fn install(f: &mut Fixture, reply: fn() -> Reply) {
        deposit_sudo(f);
        f.sources.configured.store(false, Ordering::SeqCst);
        f.vault
            .deposit(Record::Proxy {
                target: ProxyTarget {
                    host: "example.test".into(),
                    path: "/org/repo.git".into(),
                },
                location: "authorization_basic:alice".into(),
                token: Material::new(b"fake-token".to_vec()),
            })
            .unwrap();
        f.broker.vault = Arc::new(Self {
            vault: f.vault.clone(),
            calls: AtomicUsize::new(0),
            reply,
        });
    }
}
impl SecretUseTransport for AfterApproval {
    fn secret_local_use(&self, request: &Request) -> Reply {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => self.vault.secret_local_use(request),
            _ => (self.reply)(),
        }
    }
    fn secret_use(&self, params: Value) -> Reply {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => self.vault.secret_use(params),
            _ => (self.reply)(),
        }
    }
}

#[test]
fn a_delivered_secret_writes_no_line() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| deposit_sudo(f));
        assert_eq!(result, Ok(()));
        assert!(cards(&lines).is_empty(), "{lines:?}");
    }
}

#[test]
fn a_declined_card_is_logged() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| {
            deposit_sudo(f);
            *f.cards.mode.lock().unwrap() = "decline".into();
        });
        assert_eq!(result, Err(not_approved(program)));
        assert_line(&lines, program, "declined", "secret_not_approved", "el_1");
    }
}

#[test]
fn a_withdrawn_card_is_logged() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| {
            deposit_sudo(f);
            f.broker.consent = Arc::new(Changed(f.cards.clone(), |record| {
                record["state"] = json!("withdrawn")
            }));
        });
        assert_eq!(result, Err(Refusal::SecretCardLost));
        assert_line(&lines, program, "withdrawn", "secret_card_lost", "el_1");
    }
}

#[test]
fn an_expired_card_is_logged() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| {
            deposit_sudo(f);
            *f.cards.mode.lock().unwrap() = "expired".into();
        });
        assert_eq!(result, Err(expired(program)));
        assert_line(
            &lines,
            program,
            "expired",
            "secret_approval_expired",
            "el_1",
        );
    }
}

#[test]
fn an_unreadable_or_unknown_answer_is_logged() {
    let changes: [fn(&mut Value); 4] = [
        |record| record["kind"] = json!("fake-password"),
        |record| record["state"] = json!("fake-password"),
        |record| record["answered_choice_id"] = json!("fake-password"),
        |record| record["answered_choice_id"] = json!("send"),
    ];
    for change in changes {
        for program in [Program::Ssh, Program::Git] {
            let (result, lines) = asked(program, |f| {
                f.broker.consent = Arc::new(Changed(f.cards.clone(), change));
            });
            assert_eq!(result, Err(unavailable()));
            assert_line(
                &lines,
                program,
                "answer_invalid",
                "secret_approval_unavailable",
                "el_1",
            );
        }
    }
    // The vault's own card carries the answer in another member. AFT tells the
    // command "declined" here, so only the log shows that nobody declined.
    let (result, lines) = asked(Program::Sudo, |f| {
        deposit_sudo(f);
        f.broker.consent = Arc::new(Changed(f.cards.clone(), |record| {
            record["secret_use_answer"]["items"][0]["decision"] = json!("fake-password")
        }));
    });
    assert_eq!(result, Err(not_approved(Program::Sudo)));
    assert_line(
        &lines,
        Program::Sudo,
        "answer_invalid",
        "secret_not_approved",
        "el_1",
    );
}

#[test]
fn each_failed_read_of_a_card_is_logged_with_its_own_reason() {
    let refused = || ConsentError::Refused {
        code: "elicitation_invalid_request".into(),
        message: "fake-password".into(),
    };
    let answered = super::super::super::sealed_text::fixtures::fixture_record;
    let cases = [
        (
            vec![Ok(answered()), Err(refused())],
            Refusal::SecretCardLost,
            "answer_not_released",
            "secret_card_lost",
        ),
        (
            vec![
                Ok(answered()),
                Err(ConsentError::Unavailable("fake-password".into())),
            ],
            Refusal::SecretCardLost,
            "answer_not_released",
            "secret_card_lost",
        ),
        (
            vec![Err(refused())],
            Refusal::SecretCardLost,
            "card_unreadable",
            "secret_card_lost",
        ),
        (
            vec![Err(ConsentError::Unavailable("fake-password".into()))],
            Refusal::SecretCardLost,
            "route_closed",
            "secret_card_lost",
        ),
        (
            vec![Err(ConsentError::ScopeGone("fake-password".into()))],
            not_approved(Program::Sudo),
            "scope_ended",
            "secret_not_approved",
        ),
    ];
    for (reads, refusal, reason, code) in cases {
        // Without a saved password, sudo's card asks the person to type it.
        let (result, lines) = asked(Program::Sudo, |f| {
            let mut answers = vec![Ok(json!({"elicitation_id": "el_1"}))];
            answers.extend(reads);
            answers.push(Ok(json!({})));
            service(f, answers);
        });
        assert_eq!(result, Err(refusal));
        assert_line(&lines, Program::Sudo, reason, code, "el_1");
    }
}

#[test]
fn typed_text_that_cannot_be_opened_is_logged() {
    let (result, lines) = asked(Program::Sudo, |_| {});
    assert_eq!(result, Err(Refusal::SecretNotDelivered));
    assert_line(
        &lines,
        Program::Sudo,
        "typed_text_unusable",
        "secret_not_delivered",
        "el_1",
    );
}

#[test]
fn a_scope_that_ended_is_logged_before_and_after_the_answer() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| {
            deposit_sudo(f);
            *f.cards.mode.lock().unwrap() = "revoke".into();
        });
        assert_eq!(result, Err(not_approved(program)));
        assert_line(
            &lines,
            program,
            "scope_ended",
            "secret_not_approved",
            "el_1",
        );
    }
    let (result, lines) = logged(|| async {
        let f = fixture();
        let approved = f.broker.ssh_sign(ssh()).await.unwrap();
        f.scope.revoke();
        hand_over(approved).await
    });
    assert_eq!(result, Err(not_approved(Program::Ssh)));
    assert_line(
        &lines,
        Program::Ssh,
        "scope_ended",
        "secret_not_approved",
        "el_1",
    );
}

#[test]
fn a_closed_route_is_logged() {
    for program in PROGRAMS {
        let (result, lines) = logged(|| async move {
            let f = fixture();
            deposit_sudo(&f);
            *f.cards.mode.lock().unwrap() = "hold".into();
            let stop = async {
                f.cards.reading.notified().await;
                f.lost.send_replace(true);
            };
            tokio::join!(ask(&f, program), stop).0
        });
        assert_eq!(result, Err(Refusal::SecretCardLost));
        assert_line(&lines, program, "route_closed", "secret_card_lost", "el_1");
    }
}

#[test]
fn a_vault_that_does_not_give_an_approved_secret_is_logged() {
    for (program, result, code) in [
        (
            Program::Sudo,
            Err(not_approved(Program::Sudo)),
            "secret_not_approved",
        ),
        (Program::Git, Ok(()), "none"),
    ] {
        let (actual, lines) = asked(program, |f| {
            AfterApproval::install(f, || {
                Ok(Zeroizing::new(
                    br#"{"error":{"code":"not_found","class":"permanent"}}"#.to_vec(),
                ))
            })
        });
        assert_eq!(actual, result);
        assert_line(&lines, program, "vault_refused", code, "el_1");

        let (actual, lines) = asked(program, |f| {
            AfterApproval::install(f, || Err("fake-password".into()))
        });
        assert_eq!(actual, Err(unavailable()));
        assert_line(
            &lines,
            program,
            "vault_unreachable",
            "secret_approval_unavailable",
            "el_1",
        );
    }
}

#[test]
fn a_credential_helper_without_a_login_is_logged() {
    let (result, lines) = asked(Program::Git, |f| {
        f.sources.empty.store(true, Ordering::SeqCst)
    });
    assert_eq!(result, Ok(()));
    assert_line(&lines, Program::Git, "source_failed", "none", "el_1");
}

#[test]
fn a_card_that_could_not_be_filed_or_stored_is_logged() {
    for mode in ["unavailable", "lost-reply"] {
        let (result, lines) = asked(Program::Ssh, |f| {
            *f.cards.mode.lock().unwrap() = mode.into();
        });
        assert_eq!(result, Err(unavailable()));
        assert_line(
            &lines,
            Program::Ssh,
            "not_filed",
            "secret_approval_unavailable",
            "none",
        );
    }
    let (result, lines) = logged(|| async {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "filing-hold".into();
        let fail_storing = async {
            f.cards.entered.notified().await;
            f.broker
                .db
                .lock()
                .unwrap()
                .execute("DROP TABLE local_secret_pending_cards", [])
                .unwrap();
            f.cards.release.notify_one();
        };
        tokio::join!(ask(&f, Program::Ssh), fail_storing).0
    });
    assert_eq!(result, Err(unavailable()));
    assert_line(
        &lines,
        Program::Ssh,
        "storage_failed",
        "secret_approval_unavailable",
        "el_1",
    );
}

#[test]
fn a_command_that_ends_while_waiting_or_before_delivery_is_logged() {
    let (_, lines) = logged(|| async {
        let f = fixture();
        *f.cards.mode.lock().unwrap() = "hold".into();
        tokio::select! {
            biased;
            _ = ask(&f, Program::Git) => panic!("the held card ended"),
            () = f.cards.reading.notified() => {}
        }
    });
    assert_line(&lines, Program::Git, "command_ended", "none", "el_1");

    let (_, lines) = logged(|| async {
        let f = fixture();
        drop(f.broker.ssh_sign(ssh()).await.unwrap());
    });
    assert_line(&lines, Program::Ssh, "command_ended", "none", "el_1");
}
