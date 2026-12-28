//! ssh, Git and sudo against a vault that files its approval cards itself.

use super::*;

const WAITING: Duration = Duration::from_secs(5);

pub(super) fn deposit(f: &Fixture) {
    deposit_sudo(f);
    f.vault
        .deposit(Record::Ssh {
            target: target(),
            credential_id: "signing:fake-key".into(),
            signature: Material::new(b"fake-vault-signature".to_vec()),
        })
        .unwrap();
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
    f.sources.configured.store(false, Ordering::SeqCst);
}

fn waiting_fixture() -> Fixture {
    let f = fixture();
    deposit(&f);
    f.vault.files_cards(true);
    f
}

#[tokio::test(start_paused = true)]
async fn vault_filed_git_card_is_observed_until_the_vault_answers() {
    let mut f = waiting_fixture();
    let waits = aft_net::local_secret::approval_wait::ApprovalWaits::default();
    f.broker.context.approval_waits = Some(waits.clone());
    let (result, ()) = tokio::join!(deliver(&f, Program::Git), async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let open = f.vault.open_requests();
        assert!(waits.has_open_card(now_ms()));
        f.vault.approve(&open[0], VaultDuration::Once).unwrap();
    });
    assert_eq!(result.unwrap(), b"fake-token");
    assert!(!waits.has_open_card(now_ms()));
    assert_no_card_of_aft(&f);
}

#[tokio::test(start_paused = true)]
async fn ssh_disconnect_observes_vault_filing_not_the_result_of_a_saved_approval() {
    let mut f = waiting_fixture();
    let filings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    f.broker.context.approval_waits = Some(
        aft_net::local_secret::approval_wait::ApprovalWaits::observing_ssh_filings({
            let filings = filings.clone();
            move || {
                filings.fetch_add(1, Ordering::Relaxed);
            }
        }),
    );
    let (result, ()) = tokio::join!(deliver(&f, Program::Ssh), async {
        tokio::time::sleep(WAITING).await;
        let open = f.vault.open_requests();
        assert_eq!(filings.load(Ordering::Relaxed), 1);
        f.vault.approve(&open[0], VaultDuration::Hour).unwrap();
    });
    assert_eq!(result.unwrap(), b"fake-vault-signature");
    assert_eq!(
        deliver(&f, Program::Ssh).await.unwrap(),
        b"fake-vault-signature"
    );
    assert_eq!(filings.load(Ordering::Relaxed), 1);
    assert_no_card_of_aft(&f);
}

/// Run one operation up to and including the delivery of its material.
pub(super) async fn deliver(f: &Fixture, program: Program) -> Result<Vec<u8>> {
    match program {
        Program::Sudo => {
            let mut approved = f.broker.sudo(sudo()).await?;
            approved.spawn_sudo(|| ()).await?;
            approved.deliver(|value| value.expose().to_vec()).await
        }
        Program::Ssh => {
            let mut request = ssh();
            request.source = SshKey::Vault {
                credential_id: "signing:fake-key".into(),
            };
            f.broker
                .ssh_sign(request)
                .await?
                .deliver(|value| value.expose().to_vec())
                .await
        }
        _ => {
            let mut request = git();
            request.operation = GitOperation::Fetch;
            f.broker
                .git(request)
                .await?
                .expect("the vault holds a credential")
                .deliver(|value| {
                    assert_eq!(value.username.as_slice(), b"alice");
                    value.password.expose().to_vec()
                })
                .await
        }
    }
}

fn assert_no_card_of_aft(f: &Fixture) {
    assert!(f.cards.requests.lock().unwrap().is_empty());
    assert!(f.cards.withdrawals.lock().unwrap().is_empty());
    assert!(cards::pending(&f.broker.db.lock().unwrap())
        .unwrap()
        .is_empty());
}

fn pending_limit(reason: &str) -> Value {
    json!({"result":{"error":{"code":"pending_limit", "class":"transient", "reason":reason}}})
}

#[tokio::test]
async fn ssh_git_and_sudo_explain_why_a_removed_computer_gets_no_saved_key() {
    for program in [Program::Ssh, Program::Git, Program::Sudo] {
        let f = waiting_fixture();
        f.vault.reply_once(json!({"result": {"error": {
            "code": "not_found", "class": "permanent", "reason": "computer_removed"
        }}}));
        let refusal = deliver(&f, program).await.unwrap_err();
        assert_eq!(refusal.render(), "This computer isn't in the person's CortexKit account any more, so saved keys given for all their computers can't be used here.");
        assert_no_card_of_aft(&f);
    }
}

#[tokio::test]
async fn a_sudo_command_whose_vault_gives_no_reply_says_that_it_did_not_run() {
    struct VaultError(&'static str);
    impl SecretUseTransport for VaultError {
        fn secret_local_use(&self, _: &Request) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
            Err(self.0.into())
        }
        fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
            unreachable!("sudo uses secret.local_use")
        }
    }
    for error in ["secret.use route unavailable", "the call failed"] {
        let mut f = waiting_fixture();
        f.broker.vault = Arc::new(VaultError(error));
        let refusal = deliver(&f, Program::Sudo).await.unwrap_err();
        assert_eq!(
            refusal.render_for(Program::Sudo),
            "The approval service is not reachable, so the command did not run; try again later."
        );
        assert_eq!(refusal.code(), "secret_approval_unavailable");
    }
}

#[tokio::test]
async fn a_vault_that_refuses_without_asking_blames_nobody() {
    let error = |code: &str| json!({"result":{"error":{"code":code, "class":"permanent"}}});
    let several = "The vault has several saved secrets for this request, so nothing was sent.";
    let refused = "The vault refused this request, so nothing was sent.";
    let unreadable =
        "AFT could not understand the vault's answer, so nothing was sent; try again later.";
    for (reply, line) in [
        (error("ambiguous"), several),
        (error("secret_setup_incomplete"), refused),
        (json!({"result":{"later":true}}), unreadable),
    ] {
        for program in [Program::Ssh, Program::Git, Program::Sudo] {
            let f = waiting_fixture();
            f.vault.reply_once(reply.clone());
            let expected = if program == Program::Sudo {
                line.replace("so nothing was sent", "so the command did not run")
            } else {
                line.to_owned()
            };
            assert_eq!(deliver(&f, program).await.unwrap_err().render(), expected);
            assert_no_card_of_aft(&f);
        }
    }
    // A listed key that the vault doesn't have any more.
    let f = waiting_fixture();
    f.vault.reply_once(error("not_found"));
    assert_eq!(
        deliver(&f, Program::Ssh).await.unwrap_err().render(),
        "The vault has no saved secret for this request, so nothing was sent."
    );
}

async fn yes(program: Program, material: &[u8]) {
    let f = waiting_fixture();
    let (delivered, ()) = tokio::join!(deliver(&f, program), async {
        tokio::time::sleep(WAITING).await;
        let open = f.vault.open_requests();
        assert_eq!(open.len(), 1, "repeated asks are one request");
        f.vault.approve(&open[0], VaultDuration::Once).unwrap();
    });
    assert_eq!(delivered.unwrap(), material);
    assert_no_card_of_aft(&f);
}

async fn no(program: Program) {
    let declined = declined(program);
    // The fake vault's cards are open for one minute.
    for (reason, expected) in [
        ("declined", declined),
        ("expired", expired(program, 60_000)),
    ] {
        let f = waiting_fixture();
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(WAITING).await;
            f.vault.reply_once(pending_limit(reason));
        });
        assert_eq!(delivered.err(), Some(expected));
        assert_no_card_of_aft(&f);
    }
    // The person said no less than a minute ago: no card is open at all.
    let f = waiting_fixture();
    f.vault.reply_once(pending_limit("declined"));
    assert_eq!(deliver(&f, program).await.err(), Some(declined));
}

#[tokio::test(start_paused = true)]
async fn ssh_signs_after_a_yes_to_the_vaults_card() {
    yes(Program::Ssh, b"fake-vault-signature").await;
}

#[tokio::test(start_paused = true)]
async fn ssh_refuses_after_a_no_to_the_vaults_card() {
    no(Program::Ssh).await;
}

#[tokio::test(start_paused = true)]
async fn a_git_fetch_signs_in_after_a_yes_to_the_vaults_card() {
    yes(Program::Git, b"fake-token").await;
}

#[tokio::test(start_paused = true)]
async fn a_git_fetch_refuses_after_a_no_to_the_vaults_card() {
    no(Program::Git).await;
}

#[tokio::test(start_paused = true)]
async fn sudo_gets_its_password_after_a_yes_to_the_vaults_card() {
    yes(Program::Sudo, b"fake-password").await;
}

#[tokio::test(start_paused = true)]
async fn sudo_refuses_after_a_no_to_the_vaults_card() {
    no(Program::Sudo).await;
}

#[tokio::test(start_paused = true)]
async fn one_yes_to_the_vaults_card_starts_only_one_of_two_sudo_commands() {
    let f = waiting_fixture();
    let started = AtomicUsize::new(0);
    let run = || async {
        let mut approved = f.broker.sudo(sudo()).await?;
        approved
            .spawn_sudo(|| started.fetch_add(1, Ordering::SeqCst))
            .await?;
        assert!(approved.spawn_sudo(|| ()).await.is_err());
        Ok::<_, Refusal<'static>>(())
    };
    let (first, second, ()) = tokio::join!(run(), run(), async {
        tokio::time::sleep(WAITING).await;
        let open = f.vault.open_requests();
        assert_eq!(open.len(), 1);
        f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        tokio::time::sleep(WAITING).await;
        assert_eq!(started.load(Ordering::SeqCst), 1);
        f.vault.reply_once(pending_limit("declined"));
    });
    assert_eq!(started.load(Ordering::SeqCst), 1);
    let refused = [first, second].into_iter().filter_map(|run| run.err());
    assert_eq!(refused.collect::<Vec<_>>(), [declined(Program::Sudo)]);
}

#[tokio::test(start_paused = true)]
async fn sudo_checks_again_at_the_password_question_after_the_vaults_card() {
    for stop in [false, true] {
        let f = waiting_fixture();
        let (approved, ()) = tokio::join!(f.broker.sudo(sudo()), async {
            tokio::time::sleep(WAITING).await;
            let open = f.vault.open_requests();
            f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        });
        let mut approved = approved.unwrap();
        approved.spawn_sudo(|| ()).await.unwrap();
        let expected = if stop {
            f.lost.send_replace(true);
            nothing(Program::Sudo, NothingGiven::RouteLost)
        } else {
            f.scope.revoke();
            ended(Program::Sudo)
        };
        assert_eq!(
            approved
                .deliver(|_| panic!("a stopped command must not get the password"))
                .await
                .err(),
            Some(expected)
        );
    }
}

/// Counts the asks and lets a test answer some of them itself.
struct Scripted {
    vault: Arc<StrictVault>,
    asks: AtomicUsize,
    started: tokio::time::Instant,
    gone: std::ops::Range<u64>,
}

impl SecretUseTransport for Scripted {
    fn secret_local_use(
        &self,
        request: &crate::local_secret::statement::Request,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        self.asks.fetch_add(1, Ordering::SeqCst);
        if self.gone.contains(&self.started.elapsed().as_secs()) {
            return Err("the vault restarts".into());
        }
        self.vault.secret_local_use(request)
    }
    fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        unreachable!("these tests use ssh and sudo")
    }
}

fn scripted(f: &mut Fixture, gone: std::ops::Range<u64>) -> Arc<Scripted> {
    let vault = Arc::new(Scripted {
        vault: f.vault.clone(),
        asks: AtomicUsize::new(0),
        started: tokio::time::Instant::now(),
        gone,
    });
    f.broker.vault = vault.clone();
    vault
}

#[tokio::test(start_paused = true)]
async fn ssh_and_sudo_go_on_waiting_while_the_vault_restarts() {
    for program in [Program::Ssh, Program::Sudo] {
        let mut f = waiting_fixture();
        scripted(&mut f, 3..23);
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let open = f.vault.open_requests();
            f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        });
        assert!(delivered.is_ok(), "{delivered:?}");

        let mut f = waiting_fixture();
        scripted(&mut f, 3..u64::MAX);
        assert_eq!(deliver(&f, program).await.err(), Some(unavailable()));

        // Without an open card, a vault that can't be reached refuses at once.
        let mut f = waiting_fixture();
        let vault = scripted(&mut f, 0..u64::MAX);
        assert_eq!(deliver(&f, program).await.err(), Some(unavailable()));
        assert_eq!(vault.asks.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn stopping_ssh_or_sudo_stops_the_asking_and_withdraws_no_card() {
    for program in [Program::Ssh, Program::Sudo] {
        for stop in ["revoked", "lost", "dropped"] {
            let mut f = waiting_fixture();
            let vault = scripted(&mut f, 0..0);
            let wait = tokio::time::timeout(WAITING, deliver(&f, program));
            let (result, ()) = tokio::join!(wait, async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                match stop {
                    "revoked" => f.scope.revoke(),
                    "lost" => {
                        f.lost.send_replace(true);
                    }
                    _ => {}
                }
            });
            match stop {
                "revoked" => {
                    assert_eq!(result.unwrap().err(), Some(ended(program)));
                }
                "lost" => assert_eq!(
                    result.unwrap().err(),
                    Some(nothing(program, NothingGiven::WaitInterrupted))
                ),
                _ => assert!(result.is_err(), "the caller went away"),
            }
            let asks = vault.asks.load(Ordering::SeqCst);
            assert_eq!(asks, if stop == "dropped" { 3 } else { 2 });
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(vault.asks.load(Ordering::SeqCst), asks);
            assert_no_card_of_aft(&f);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn ssh_and_sudo_wait_ten_minutes_for_a_card_whose_end_the_vault_does_not_name() {
    for program in [Program::Ssh, Program::Sudo] {
        let f = waiting_fixture();
        f.vault.names_no_end();
        let clock = Arc::new(AtomicI64::new(10_000));
        TEST_CLOCK
            .scope(clock.clone(), async {
                let (delivered, ()) = tokio::join!(deliver(&f, program), async {
                    tokio::time::sleep(WAITING).await;
                    clock.store(610_000, Ordering::SeqCst);
                });
                assert_eq!(delivered.err(), Some(expired(program, CARD_OPEN_MS)));
            })
            .await;
        assert_no_card_of_aft(&f);
    }
}

#[tokio::test(start_paused = true)]
async fn ssh_and_sudo_wait_for_the_vaults_card_until_its_own_end_after_a_day_at_most() {
    const HOUR: i64 = 3_600_000;
    for program in [Program::Ssh, Program::Sudo] {
        for (lifetime, hours) in [(3 * HOUR, 3), (72 * HOUR, 24)] {
            let f = waiting_fixture();
            f.vault.card_lifetime(lifetime as u64);
            let start = now_ms();
            let clock = Arc::new(AtomicI64::new(start));
            TEST_CLOCK
                .scope(clock.clone(), async {
                    let asking = deliver(&f, program);
                    tokio::pin!(asking);
                    // The clock jumps, so every step leaves room for an ask.
                    for passed in [0, 11 * 60_000, hours * HOUR - 60_000] {
                        clock.store(start + passed, Ordering::SeqCst);
                        assert!(
                            tokio::time::timeout(WAITING, &mut asking).await.is_err(),
                            "{program:?} still waits after {passed} ms"
                        );
                    }
                    // The card began a moment after `start`, on the real clock.
                    clock.store(start + hours * HOUR + 60_000, Ordering::SeqCst);
                    assert_eq!(asking.await.err(), Some(expired(program, hours * HOUR)));
                })
                .await;
            assert_no_card_of_aft(&f);
        }
    }
}

#[test]
fn ssh_git_and_sudo_refuse_soon_when_the_vault_saved_no_card() {
    for program in [Program::Ssh, Program::Git, Program::Sudo] {
        let (_, lines) = aft_base::logging::capture_log_lines(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap()
                .block_on(async {
                    let f = waiting_fixture();
                    f.vault.files_cards(false);
                    let started = tokio::time::Instant::now();
                    assert_eq!(
                        deliver(&f, program).await.err(),
                        Some(nothing(program, NothingGiven::VaultSavedNoCard))
                    );
                    assert_eq!(started.elapsed().as_secs(), 10);
                    assert_no_card_of_aft(&f);
                });
        });
        let named: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("by the vault"))
            .collect();
        assert_eq!(named.len(), 1, "{lines:?}");
        assert!(named[0].ends_with("code=no_card_saved"), "{lines:?}");
    }
}

/// Plays one recorded case: every ask gets the next reply, and the clock shows
/// the time at which the vault gave it.
struct Recorded {
    steps: Vec<Value>,
    asks: Mutex<Vec<Duration>>,
    started: tokio::time::Instant,
    clock: Arc<AtomicI64>,
}

impl SecretUseTransport for Recorded {
    fn secret_local_use(
        &self,
        request: &crate::local_secret::statement::Request,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        let mut asks = self.asks.lock().unwrap();
        let step = &self.steps[asks.len()];
        asks.push(self.started.elapsed());
        let method = if request.is_ssh_sign() {
            "secret.ssh_sign"
        } else {
            "secret.use"
        };
        assert_eq!(
            json!({"method":method, "params":request.to_params()}),
            step["request"]
        );
        self.clock
            .store(step["at_ms"].as_i64().unwrap(), Ordering::SeqCst);
        Ok(Zeroizing::new(
            serde_json::to_vec(&step["response"]).unwrap(),
        ))
    }
    fn secret_use(&self, _: Value) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
        unreachable!("the recordings hold no Git sign-in")
    }
}

#[tokio::test(start_paused = true)]
async fn the_vaults_recordings_of_sudo_and_ssh_end_with_the_released_secret() {
    use base64::Engine;
    let base64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../../aft-net/tests/fixtures/secret/secret-use-fleet-v1/samples.json"
    ))
    .unwrap();
    for (name, program) in [("sudo", Program::Sudo), ("ssh_sign", Program::Ssh)] {
        let case = cases
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["case"] == name)
            .unwrap();
        let steps = case["steps"].as_array().unwrap().clone();
        let params = steps[0]["request"]["params"].clone();
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        let mut f = fixture();
        // What the person sees is part of an ssh request itself, but of the
        // target of a sudo request.
        let shown = if program == Program::Sudo {
            &params["target"]
        } else {
            &params
        };
        f.broker.context.stamp = serde_json::from_value(params["stamp"].clone()).unwrap();
        f.broker.context.argv = text(&shown["command"])
            .split(' ')
            .map(str::to_owned)
            .collect();
        f.broker.context.workdir = text(&shown["workdir"]);
        f.broker.authorization = Arc::new(Authorization::new(&f.broker.context.stamp));
        let clock = Arc::new(AtomicI64::new(steps[0]["at_ms"].as_i64().unwrap()));
        let vault = Arc::new(Recorded {
            steps: steps.clone(),
            asks: Mutex::default(),
            started: tokio::time::Instant::now(),
            clock: clock.clone(),
        });
        f.broker.vault = vault.clone();
        let last = &steps.last().unwrap()["response"]["result"];
        let (delivered, expected) = TEST_CLOCK
            .scope(clock, async {
                if program == Program::Sudo {
                    f.broker.context.purpose = text(&shown["purpose"]);
                    let mut request = sudo();
                    request.target_user = text(&shown["target"]["user"]);
                    request.expects = text(&shown["expects"]);
                    request.undoable = Undoable::No;
                    let mut approved = f.broker.sudo(request).await.unwrap();
                    approved.spawn_sudo(|| ()).await.unwrap();
                    (
                        approved.deliver(|value| value.expose().to_vec()).await,
                        text(&last["value"]).into_bytes(),
                    )
                } else {
                    let mut request = ssh();
                    request.source = SshKey::Vault {
                        credential_id: text(&params["key"]),
                    };
                    request.data = base64.decode(text(&params["data"])).unwrap();
                    request.target = serde_json::from_value(params["target"].clone()).unwrap();
                    let approved = f.broker.ssh_sign(request).await.unwrap();
                    (
                        approved.deliver(|value| value.expose().to_vec()).await,
                        base64.decode(text(&last["signature_b64url"])).unwrap(),
                    )
                }
            })
            .await;
        assert_eq!(delivered.unwrap(), expected, "{name}");
        // The recorded pace is AFT's own.
        let first = steps[0]["at_ms"].as_u64().unwrap();
        let recorded: Vec<_> = steps
            .iter()
            .map(|step| (step["at_ms"].as_u64().unwrap() - first) / 1_000)
            .collect();
        let asks = vault.asks.lock().unwrap();
        assert_eq!(
            asks.iter().map(Duration::as_secs).collect::<Vec<_>>(),
            recorded
        );
        assert_no_card_of_aft(&f);
    }
}
