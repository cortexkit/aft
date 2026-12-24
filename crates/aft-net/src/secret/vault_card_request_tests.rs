//! One request that waits for a card the vault filed itself, with a paused clock.

use super::requests::{ApprovalMetadata, Connection, RequestSecrets, UseError};
use super::vault_card::VaultFault;
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

type Answers = Box<dyn Fn(usize, Duration) -> UseAnswer + Send + Sync>;

/// Answers from the number of the ask and the time since the first one.
struct Vault {
    answers: Answers,
    started: Mutex<Option<Instant>>,
    asks: Mutex<Vec<Duration>>,
    running: AtomicUsize,
    overlapped: AtomicBool,
}

impl Vault {
    fn new(answers: impl Fn(usize, Duration) -> UseAnswer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            answers: Box::new(answers),
            started: Mutex::default(),
            asks: Mutex::default(),
            running: AtomicUsize::new(0),
            overlapped: AtomicBool::new(false),
        })
    }

    fn asks(&self) -> Vec<u64> {
        self.asks
            .lock()
            .unwrap()
            .iter()
            .map(Duration::as_secs)
            .collect()
    }
}

impl SecretVault for Vault {
    fn use_secret(&self, _: &SecretScope, label: &str, asked: &ApiKeyTarget) -> UseAnswer {
        assert_eq!((label, asked), ("test", &target()));
        if self.running.fetch_add(1, Ordering::SeqCst) != 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        let since = self
            .started
            .lock()
            .unwrap()
            .get_or_insert_with(Instant::now)
            .elapsed();
        let count = {
            let mut asks = self.asks.lock().unwrap();
            asks.push(since);
            asks.len()
        };
        let answer = (self.answers)(count, since);
        self.running.fetch_sub(1, Ordering::SeqCst);
        answer
    }

    fn audit(&self, _: &secret_rules::audit::AuditRecordV1) -> Result<(), AuditError> {
        Ok(())
    }
}

fn target() -> ApiKeyTarget {
    ApiKeyTarget {
        scheme: "https".into(),
        host: "x.test".into(),
        port: Some(443),
        path: "/v1".into(),
    }
}

fn scope(reference: &str) -> SecretScope {
    SecretScope::from_stamp(
        &serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal"},
            "ref": reference,
            "scope_epoch": 7,
            "kind": "head",
            "owner_authorized": true,
        }))
        .unwrap(),
    )
}

fn released() -> UseAnswer {
    UseAnswer::Released(ReleasedApiKey::new(
        "authorization_bearer".into(),
        Material::new(b"test-key-12345678".to_vec()),
    ))
}

const CARD: &str = "card-a";

fn filed(id: &str, expires_at_ms: u64) -> UseAnswer {
    UseAnswer::CardFiled(FiledCard {
        request_id: Some(id.into()),
        expires_at_ms: Some(expires_at_ms),
    })
}

fn too_many(reason: Option<RefusalReason>) -> UseAnswer {
    UseAnswer::Failed(VaultFault::Refused {
        code: "pending_limit".into(),
        transient: true,
        reason,
    })
}

fn secrets(vault: &Arc<Vault>, reference: &str) -> RequestSecrets {
    // No consent context: a request that tried to file a card of its own
    // would be refused here.
    RequestSecrets::new(vault.clone(), scope(reference), None)
}

async fn run(vault: &Arc<Vault>, reference: &str) -> Result<UseAnswer, UseError> {
    secrets(vault, reference)
        .use_in_request("test", &target(), |_| async { Ok(()) })
        .await
}

#[tokio::test(start_paused = true)]
async fn a_key_is_released_after_waiting_for_a_card_the_vault_filed() {
    // A card with an id is open, even if the vault doesn't say until when.
    for expires_at_ms in [None, Some(u64::MAX)] {
        let vault = Vault::new(move |count, _| match count {
            1..=3 => UseAnswer::CardFiled(FiledCard {
                request_id: Some(CARD.into()),
                expires_at_ms,
            }),
            _ => released(),
        });
        let secrets = secrets(&vault, "released");
        let seen = Mutex::new(Vec::new());
        let connections = Mutex::new(Vec::new());
        let answer = secrets
            .use_planned_with_metadata(
                "test",
                &target(),
                |_| Ok(()),
                |_| Ok(()),
                |needed| {
                    connections.lock().unwrap().push(needed);
                    // Between two asks the wait is shown like every other one.
                    assert_eq!(
                        secrets.status(),
                        ["secret test: waiting for your approval for x.test (requests wait up to 10 minutes)"]
                    );
                    assert_eq!(secrets.waiting(), 1);
                    assert!(secrets.activity().snapshot().0);
                    assert!(consent::pending_scope_stamps()
                        .iter()
                        .any(|stamp| stamp.scope_ref == "released"));
                    async { Ok(()) }
                },
                |metadata: Option<ApprovalMetadata>| seen.lock().unwrap().push(metadata),
            )
            .await
            .unwrap();
        assert!(matches!(answer, UseAnswer::Released(_)));
        assert_eq!(vault.asks(), [0, 2, 4, 6]);
        assert!(!vault.overlapped.load(Ordering::SeqCst));
        // Every ask can release the key, so each repeated one was preceded by
        // a check of the connection.
        assert_eq!(*connections.lock().unwrap(), [Connection::Fresh; 3]);
        assert!(secrets.status().is_empty());
        assert!(!secrets.activity().snapshot().0);
        assert!(!consent::pending_scope_stamps()
            .iter()
            .any(|stamp| stamp.scope_ref == "released"));
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        let metadata = seen[0].as_ref().unwrap();
        assert!(metadata.filed_by_vault);
        assert_eq!(metadata.request_id.as_deref(), Some(CARD));
        assert!(seen[1].is_none(), "a released key names no open card");
    }
}

#[tokio::test(start_paused = true)]
async fn a_no_and_an_expired_card_end_the_wait_like_an_answer_to_a_card_of_aft() {
    let now = now_ms();
    type Case = (Box<dyn Fn(usize) -> UseAnswer + Send + Sync>, bool, usize);
    let cases: Vec<Case> = vec![
        // The vault names the no, also when this request saw no card before.
        (
            Box::new(|_| too_many(Some(RefusalReason::Declined))),
            true,
            1,
        ),
        (
            Box::new(|_| too_many(Some(RefusalReason::Expired))),
            false,
            1,
        ),
        // A new card after the end of the old one: this request waited for the old one.
        (
            Box::new(move |count| match count {
                1 => filed("card-a", now),
                _ => filed("card-b", now + 600_000),
            }),
            false,
            2,
        ),
    ];
    for (index, (answer, declined, asks)) in cases.into_iter().enumerate() {
        let vault = Vault::new(move |count, _| answer(count));
        let error = run(&vault, "ended").await.unwrap_err();
        assert_eq!(
            matches!(error, UseError::Declined),
            declined,
            "{index}: {error:?}"
        );
        assert_eq!(matches!(error, UseError::Expired), !declined, "{index}");
        assert_eq!(vault.asks().len(), asks, "{index}");
    }
}

#[tokio::test(start_paused = true)]
async fn too_many_open_cards_is_not_taken_for_a_no() {
    for (first, asks) in [(None, 1), (Some(filed("card-a", u64::MAX)), 2)] {
        let first = Mutex::new(first);
        let vault = Vault::new(move |_, _| first.lock().unwrap().take().unwrap_or(too_many(None)));
        let answer = run(&vault, "limit").await.unwrap();
        assert!(
            matches!(&answer, UseAnswer::Failed(fault) if fault.code() == "pending_limit"),
            "{answer:?}"
        );
        assert_eq!(vault.asks().len(), asks);
    }
}

#[tokio::test(start_paused = true)]
async fn a_one_time_yes_used_by_another_command_leaves_this_request_waiting() {
    let vault = Vault::new(|count, _| match count {
        1 | 2 => filed("card-a", u64::MAX),
        3 => filed("card-b", u64::MAX),
        _ => released(),
    });
    let ids = Mutex::new(Vec::new());
    let answer = secrets(&vault, "once")
        .use_planned_with_metadata(
            "test",
            &target(),
            |_| Ok(()),
            |_| Ok(()),
            |_| async { Ok(()) },
            |metadata: Option<ApprovalMetadata>| {
                if let Some(metadata) = metadata {
                    ids.lock().unwrap().push(metadata.request_id.unwrap());
                }
            },
        )
        .await
        .unwrap();
    assert!(matches!(answer, UseAnswer::Released(_)));
    assert_eq!(ids.into_inner().unwrap(), ["card-a", "card-b"]);
}

#[tokio::test(start_paused = true)]
async fn a_vault_that_is_gone_for_twenty_seconds_does_not_end_the_wait() {
    let vault = Vault::new(|_, since| match since.as_secs() {
        0..=3 => filed(CARD, u64::MAX),
        4..=23 => UseAnswer::Failed(VaultFault::Transport),
        24..=29 => UseAnswer::Failed(VaultFault::Refused {
            code: "grant_revocations_pending".into(),
            transient: true,
            reason: None,
        }),
        30..=39 => filed(CARD, u64::MAX),
        _ => released(),
    });
    assert!(matches!(
        run(&vault, "gone").await,
        Ok(UseAnswer::Released(_))
    ));
    let asks = vault.asks();
    assert!(
        asks.windows(2).all(|pair| pair[1] - pair[0] == 2),
        "the vault must hear from the wait regularly: {asks:?}"
    );

    let vault = Vault::new(|count, _| match count {
        1 => filed(CARD, u64::MAX),
        _ => UseAnswer::Failed(VaultFault::Transport),
    });
    let answer = run(&vault, "gone").await.unwrap();
    assert!(matches!(answer, UseAnswer::Failed(VaultFault::Transport)));
    assert_eq!(vault.asks().last(), Some(&62));
}

#[tokio::test(start_paused = true)]
async fn a_request_without_a_saved_card_is_never_shown_as_waiting_and_refuses_soon() {
    for (answers, asks) in [
        // No card at all, and a card that the vault lost after four seconds.
        (vec![], 6),
        (vec![filed(CARD, u64::MAX), filed(CARD, u64::MAX)], 8),
    ] {
        let cards = answers.len();
        let answers = Mutex::new(answers);
        let vault = Vault::new(move |_, _| {
            let card = answers.lock().unwrap().pop();
            card.unwrap_or(UseAnswer::Failed(VaultFault::NoCardSaved))
        });
        let secrets = secrets(&vault, "unsaved");
        let answer = secrets
            .use_planned_with_metadata(
                "test",
                &target(),
                |_| Ok(()),
                |_| Ok(()),
                |_| {
                    let waiting = vault.asks().len() <= cards;
                    assert_eq!(secrets.waiting(), usize::from(waiting));
                    assert_eq!(secrets.activity().snapshot().0, waiting);
                    async { Ok(()) }
                },
                |_| {},
            )
            .await
            .unwrap();
        assert!(
            matches!(&answer, UseAnswer::Failed(fault) if fault.code() == "no_card_saved"),
            "{answer:?}"
        );
        assert_eq!(vault.asks().len(), asks);
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_transient_error_before_a_card_is_asked_again_for_ten_seconds_only() {
    let pending = || {
        UseAnswer::Failed(VaultFault::Refused {
            code: "grant_revocations_pending".into(),
            transient: true,
            reason: None,
        })
    };
    let vault = Vault::new(move |count, _| if count < 3 { pending() } else { released() });
    let secrets = secrets(&vault, "transient");
    let answer = secrets
        .use_in_request("test", &target(), |_| {
            assert!(secrets.status().is_empty(), "nobody is asked anything");
            async { Ok(()) }
        })
        .await;
    assert!(matches!(answer, Ok(UseAnswer::Released(_))));

    let vault = Vault::new(move |_, _| pending());
    let answer = run(&vault, "transient").await.unwrap();
    assert!(
        matches!(&answer, UseAnswer::Failed(fault) if fault.code() == "grant_revocations_pending")
    );
    assert_eq!(vault.asks(), [0, 2, 4, 6, 8, 10]);
}

#[tokio::test(start_paused = true)]
async fn stopping_the_command_or_ending_its_scope_stops_the_asking() {
    let vault = Vault::new(|_, _| filed(CARD, u64::MAX));
    let stopped = Arc::new(AtomicBool::new(false));
    let check = stopped.clone();
    let secrets =
        secrets(&vault, "stopped").with_request_cancellation(move || check.load(Ordering::SeqCst));
    let label = target();
    let wait = secrets.use_in_request("test", &label, |_| async { Ok(()) });
    let (answer, ()) = tokio::join!(wait, async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        stopped.store(true, Ordering::SeqCst);
    });
    assert!(matches!(answer, Err(UseError::Unavailable)), "{answer:?}");
    assert_eq!(vault.asks(), [0, 2, 4]);

    let vault = Vault::new(|_, _| filed(CARD, u64::MAX));
    let (answer, ()) = tokio::join!(run(&vault, "revoked"), async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        consent::revoke_scope(scope("another").stamp());
        tokio::time::sleep(Duration::from_secs(2)).await;
        consent::revoke_scope(scope("revoked").stamp());
    });
    assert!(matches!(answer, Err(UseError::Cancelled)), "{answer:?}");
    assert_eq!(vault.asks(), [0, 2, 4, 6]);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_wait_asks_no_more_and_leaves_no_status() {
    let vault = Vault::new(|_, _| filed(CARD, u64::MAX));
    let secrets = secrets(&vault, "dropped");
    let label = target();
    assert!(tokio::time::timeout(
        Duration::from_secs(5),
        secrets.use_in_request("test", &label, |_| async { Ok(()) }),
    )
    .await
    .is_err());
    assert!(secrets.status().is_empty());
    assert!(!secrets.activity().snapshot().0);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(vault.asks(), [0, 2, 4]);
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_target_is_tried_again_and_never_risks_a_release() {
    // One failed attempt to connect.
    let vault = Vault::new(|count, _| {
        if count < 3 {
            filed(CARD, u64::MAX)
        } else {
            released()
        }
    });
    let attempts = AtomicUsize::new(0);
    let answer = secrets(&vault, "target")
        .use_in_request("test", &target(), |_| {
            let failed = attempts.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if failed {
                    Err(UseError::HostNotReached)
                } else {
                    Ok(())
                }
            }
        })
        .await;
    assert!(matches!(answer, Ok(UseAnswer::Released(_))));
    assert_eq!(vault.asks(), [0, 4, 6]);

    // A target that stays away, refusing at once or not answering at all.
    for hangs in [false, true] {
        let vault = Vault::new(|_, _| filed(CARD, u64::MAX));
        let started = Instant::now();
        let answer = secrets(&vault, "target")
            .use_in_request("test", &target(), |_| async move {
                if hangs {
                    std::future::pending::<()>().await;
                }
                Err(UseError::HostNotReached)
            })
            .await;
        assert!(matches!(answer, Err(UseError::HostNotReached)));
        assert_eq!(vault.asks(), [0], "no ask without a ready target");
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}
