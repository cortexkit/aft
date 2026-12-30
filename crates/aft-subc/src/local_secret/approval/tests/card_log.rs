//! What the command reads and what the log says for each way in which an asked
//! card gives the command nothing.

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
        Program::Door => unreachable!("the door does not use vault delivery"),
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

const ASKER_ENDED: &str = "The Fonso or worker that asked has ended, so nothing was sent.";

/// `sentence` is as ssh and Git say it; a sudo command "did not run" instead.
fn assert_reads(result: Result<()>, program: Program, sentence: &str) {
    let expected = if program == Program::Sudo {
        sentence.replace("so nothing was sent", "so the command did not run")
    } else {
        sentence.to_owned()
    };
    assert_eq!(result.unwrap_err().render(), expected);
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
    fn read<'a>(&'a self, id: &'a str, first: bool) -> ApprovalFuture<'a, Value> {
        Box::pin(async move {
            let mut record = self.0.read(id, first).await?;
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
        f.vault
            .deposit(Record::Ssh {
                target: target(),
                credential_id: "signing:fake-key".into(),
                signature: Material::new(b"signature".to_vec()),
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
        assert_eq!(result, Err(declined(program)));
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
        assert_reads(
            result,
            program,
            "The approval card was withdrawn, so nothing was sent.",
        );
        assert_line(
            &lines,
            program,
            "withdrawn",
            "secret_card_withdrawn",
            "el_1",
        );
    }
}

#[test]
fn an_expired_card_is_logged() {
    for program in PROGRAMS {
        let (result, lines) = asked(program, |f| {
            deposit_sudo(f);
            *f.cards.mode.lock().unwrap() = "expired".into();
        });
        // The fake vault keeps its card for sudo open for one minute.
        let open_ms = if program == Program::Sudo {
            60_000
        } else {
            CARD_OPEN_MS
        };
        assert_eq!(result, Err(expired(program, open_ms)));
        if program == Program::Sudo {
            assert_eq!(
                result.unwrap_err().render(),
                "No answer to the sudo request within 1 minute; the command did not run."
            );
        }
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
    const UNREADABLE_ANSWER: &str =
        "AFT could not understand the card's answer, so nothing was sent; run the command again.";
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
            assert_reads(result, program, UNREADABLE_ANSWER);
            assert_line(
                &lines,
                program,
                "answer_invalid",
                "secret_answer_invalid",
                "el_1",
            );
        }
    }
    // The vault's own card carries the answer in another member.
    let (result, lines) = asked(Program::Sudo, |f| {
        deposit_sudo(f);
        f.broker.consent = Arc::new(Changed(f.cards.clone(), |record| {
            record["secret_use_answer"]["items"][0]["decision"] = json!("fake-password")
        }));
    });
    assert_reads(result, Program::Sudo, UNREADABLE_ANSWER);
    assert_line(
        &lines,
        Program::Sudo,
        "answer_invalid",
        "secret_answer_invalid",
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
    let not_deleted = "The approval service did not confirm that it deleted the answer, so nothing was sent; run the command again.";
    let not_shown = "The approval service could not show AFT the card's answer, so nothing was sent; run the command again.";
    let cases = [
        (
            vec![Ok(answered()), Err(refused())],
            not_deleted,
            "answer_not_released",
            "secret_answer_not_deleted",
        ),
        (
            vec![
                Ok(answered()),
                Err(ConsentError::Unavailable("fake-password".into())),
            ],
            not_deleted,
            "answer_not_released",
            "secret_answer_not_deleted",
        ),
        (
            vec![Err(refused())],
            not_shown,
            "card_unreadable",
            "secret_card_unreadable",
        ),
        (
            // Only the second read ends the wait: the card outlives a lost one.
            vec![
                Err(ConsentError::Unavailable("fake-password".into())),
                Err(refused()),
            ],
            not_shown,
            "card_unreadable",
            "secret_card_unreadable",
        ),
        (
            vec![Err(ConsentError::ScopeGone("fake-password".into()))],
            ASKER_ENDED,
            "scope_ended",
            "secret_asker_ended",
        ),
    ];
    for (reads, sentence, reason, code) in cases {
        // Without a saved password, sudo's card asks the person to type it.
        let (result, lines) = asked(Program::Sudo, |f| {
            let mut answers = vec![Ok(json!({"elicitation_id": "el_1"}))];
            answers.extend(reads);
            answers.push(Ok(json!({})));
            service(f, answers);
        });
        assert_reads(result, Program::Sudo, sentence);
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
        assert_reads(result, program, ASKER_ENDED);
        assert_line(&lines, program, "scope_ended", "secret_asker_ended", "el_1");
    }
    let (result, lines) = logged(|| async {
        let f = fixture();
        let approved = f.broker.ssh_sign(ssh()).await.unwrap();
        f.scope.revoke();
        hand_over(approved).await
    });
    assert_reads(result, Program::Ssh, ASKER_ENDED);
    assert_line(
        &lines,
        Program::Ssh,
        "scope_ended",
        "secret_asker_ended",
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
        // Only the sudo card shows the vault's statement here, so it stays open.
        let refusal = if program == Program::Sudo {
            nothing(program, NothingGiven::WaitInterrupted)
        } else {
            Refusal::SecretCardLost
        };
        assert_eq!(result, Err(refusal));
        assert_line(&lines, program, "route_closed", refusal.code(), "el_1");
    }
}

#[test]
fn a_vault_that_does_not_give_an_approved_secret_is_logged() {
    let refused = "The vault did not give the approved secret, so nothing was sent.";
    let silent =
        "The vault did not answer after the approval, so nothing was sent; try again later.";
    let replies: [(fn() -> Reply, _, _, _); 5] = [
        (
            || {
                Ok(Zeroizing::new(
                    br#"{"error":{"code":"not_found","class":"permanent"}}"#.to_vec(),
                ))
            },
            refused,
            "vault_refused",
            "secret_vault_refused",
        ),
        (
            || {
                Ok(Zeroizing::new(
                    br#"{"error":{"code":"later_code","class":"permanent"}}"#.to_vec(),
                ))
            },
            refused,
            "vault_refused",
            "secret_vault_refused",
        ),
        (
            || Ok(Zeroizing::new(b"fake-password".to_vec())),
            refused,
            "vault_refused",
            "secret_vault_refused",
        ),
        (
            || Err("fake-password".into()),
            silent,
            "vault_unreachable",
            "secret_vault_silent",
        ),
        (
            || Err("secret.use route unavailable".into()),
            silent,
            "vault_unreachable",
            "secret_vault_silent",
        ),
    ];
    for program in PROGRAMS {
        for (reply, sentence, reason, code) in replies {
            let (actual, lines) = logged(|| async move {
                let mut f = fixture();
                AfterApproval::install(&mut f, reply);
                if program != Program::Ssh {
                    return ask(&f, program).await;
                }
                let mut request = ssh();
                request.source = SshKey::Vault {
                    credential_id: "signing:fake-key".into(),
                };
                hand_over(f.broker.ssh_sign(request).await?).await
            });
            assert_reads(actual, program, sentence);
            assert_line(&lines, program, reason, code, "el_1");
        }
    }
}

#[test]
fn a_saved_password_that_sudo_cannot_read_blames_no_typed_text() {
    let (result, lines) = asked(Program::Sudo, |f| {
        f.vault
            .deposit(Record::Sudo {
                target: SudoTarget {
                    user: "root".into(),
                },
                password: Material::new(b"fake-password\n".to_vec()),
            })
            .unwrap();
    });
    assert_reads(
        result,
        Program::Sudo,
        "The saved sudo password is too long or holds a line break, so nothing was sent.",
    );
    assert_line(
        &lines,
        Program::Sudo,
        "typed_text_unusable",
        "sudo_password_unusable",
        "el_1",
    );
}

#[test]
fn a_credential_helper_without_a_login_is_logged() {
    let (result, lines) = asked(Program::Git, |f| {
        f.sources.empty.store(true, Ordering::SeqCst)
    });
    let no_login = "Git's credential helper has no login for this site, so nothing was sent.";
    assert_reads(result, Program::Git, no_login);
    assert_line(&lines, Program::Git, "source_failed", "none", "el_1");

    // A vault that can't be reached either isn't what the person said yes to.
    let (result, _) = asked(Program::Git, |f| {
        f.sources.empty.store(true, Ordering::SeqCst);
        f.broker.vault = Arc::new(AfterApproval {
            vault: f.vault.clone(),
            calls: AtomicUsize::new(1),
            reply: || Err("fake-password".into()),
        });
    });
    assert_reads(result, Program::Git, no_login);
}

#[test]
fn an_ssh_agent_that_gives_no_signature_is_logged() {
    struct Silent;
    impl SshSigner for Silent {
        fn agent_sign<'a>(&'a self, _: &'a [u8], _: &'a [u8]) -> ApprovalFuture<'a, Material> {
            Box::pin(async { Err(Refusal::SecretNotDelivered) })
        }
        fn file_sign<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
            _: &'a [u8],
            _: Material,
        ) -> ApprovalFuture<'a, Material> {
            unreachable!("the key is in the agent")
        }
    }
    let (result, lines) = asked(Program::Ssh, |f| f.broker.signer = Arc::new(Silent));
    assert_reads(
        result,
        Program::Ssh,
        "The user's ssh agent gave no signature, so nothing was sent.",
    );
    assert_line(
        &lines,
        Program::Ssh,
        "source_failed",
        "ssh_agent_gave_nothing",
        "el_1",
    );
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
    assert_reads(
        result,
        Program::Ssh,
        "AFT could not save the approval, so nothing was sent; run the command again.",
    );
    assert_line(
        &lines,
        Program::Ssh,
        "storage_failed",
        "secret_approval_not_saved",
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
