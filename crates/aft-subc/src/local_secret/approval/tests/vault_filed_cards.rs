//! ssh, Git and sudo against a vault that files its approval cards itself.

use super::*;

const WAITING: Duration = Duration::from_secs(5);

fn deposit(f: &Fixture) {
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

fn waiting_fixture(ids: bool) -> Fixture {
    let f = fixture();
    deposit(&f);
    f.vault.files_cards(ids);
    f
}

/// Run one operation up to and including the delivery of its material.
async fn deliver(f: &Fixture, program: Program) -> Result<Vec<u8>> {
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

fn pending_limit(reason: Option<&str>) -> Value {
    let mut error = json!({"code":"pending_limit", "class":"transient"});
    if let Some(reason) = reason {
        error["reason"] = json!(reason);
    }
    json!({"result":{"error":error}})
}

async fn yes(program: Program, material: &[u8]) {
    for ids in [false, true] {
        let f = waiting_fixture(ids);
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(WAITING).await;
            let open = f.vault.open_requests();
            assert_eq!(open.len(), 1, "repeated asks are one request");
            f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        });
        assert_eq!(delivered.unwrap(), material);
        assert_no_card_of_aft(&f);
    }
}

async fn no(program: Program) {
    for (ids, reason, expected) in [
        (true, Some("declined"), not_approved(program)),
        (false, None, not_approved(program)),
        (true, Some("expired"), expired(program)),
    ] {
        let f = waiting_fixture(ids);
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(WAITING).await;
            f.vault.reply_once(pending_limit(reason));
        });
        assert_eq!(delivered.err(), Some(expected));
        assert_no_card_of_aft(&f);
    }
    // The person said no less than a minute ago: no card is open at all.
    let f = waiting_fixture(true);
    f.vault.reply_once(pending_limit(Some("declined")));
    assert_eq!(
        deliver(&f, program).await.err(),
        Some(not_approved(program))
    );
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
    let f = waiting_fixture(true);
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
        f.vault.reply_once(pending_limit(Some("declined")));
    });
    assert_eq!(started.load(Ordering::SeqCst), 1);
    let refused = [first, second].into_iter().filter_map(|run| run.err());
    assert_eq!(refused.collect::<Vec<_>>(), [not_approved(Program::Sudo)]);
}

#[tokio::test(start_paused = true)]
async fn sudo_checks_again_at_the_password_question_after_the_vaults_card() {
    for stop in [false, true] {
        let f = waiting_fixture(true);
        let (approved, ()) = tokio::join!(f.broker.sudo(sudo()), async {
            tokio::time::sleep(WAITING).await;
            let open = f.vault.open_requests();
            f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        });
        let mut approved = approved.unwrap();
        approved.spawn_sudo(|| ()).await.unwrap();
        let expected = if stop {
            f.lost.send_replace(true);
            Refusal::SecretCardLost
        } else {
            f.scope.revoke();
            not_approved(Program::Sudo)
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
        let mut f = waiting_fixture(true);
        scripted(&mut f, 3..23);
        let (delivered, ()) = tokio::join!(deliver(&f, program), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let open = f.vault.open_requests();
            f.vault.approve(&open[0], VaultDuration::Once).unwrap();
        });
        assert!(delivered.is_ok(), "{delivered:?}");

        let mut f = waiting_fixture(true);
        scripted(&mut f, 3..u64::MAX);
        assert_eq!(deliver(&f, program).await.err(), Some(unavailable()));

        // Without an open card, a vault that can't be reached refuses at once.
        let mut f = waiting_fixture(true);
        let vault = scripted(&mut f, 0..u64::MAX);
        assert_eq!(deliver(&f, program).await.err(), Some(unavailable()));
        assert_eq!(vault.asks.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn stopping_ssh_or_sudo_stops_the_asking_and_withdraws_no_card() {
    for program in [Program::Ssh, Program::Sudo] {
        for stop in ["revoked", "lost", "dropped"] {
            let mut f = waiting_fixture(true);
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
                    assert_eq!(result.unwrap().err(), Some(not_approved(program)));
                }
                "lost" => assert_eq!(result.unwrap().err(), Some(Refusal::SecretCardLost)),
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
async fn ssh_and_sudo_stop_waiting_for_the_vaults_card_after_ten_minutes() {
    for program in [Program::Ssh, Program::Sudo] {
        let f = waiting_fixture(false);
        let clock = Arc::new(AtomicI64::new(10_000));
        TEST_CLOCK
            .scope(clock.clone(), async {
                let (delivered, ()) = tokio::join!(deliver(&f, program), async {
                    tokio::time::sleep(WAITING).await;
                    clock.store(610_000, Ordering::SeqCst);
                });
                assert_eq!(delivered.err(), Some(expired(program)));
            })
            .await;
        assert_no_card_of_aft(&f);
    }
}
