use super::*;
use std::sync::{atomic::Ordering, Arc, MutexGuard};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_wait_passes_cancellation_to_hold_and_withdraws_a_failed_await() {
    struct Transport {
        entered: tokio::sync::Notify,
        observed: std::sync::atomic::AtomicBool,
        withdrawals: std::sync::atomic::AtomicUsize,
        fail: bool,
    }
    impl SecretConsentTransport for Transport {
        fn file(&self, _: &SecretConsentRequest) -> ConsentOutcome {
            panic!("the explicit hold must receive cancellation")
        }
        fn hold(&self, _: &SecretConsentRequest, cancel: &Cancellation) -> ConsentOutcome {
            self.entered.notify_one();
            if self.fail {
                return ConsentOutcome::Unavailable {
                    detail: "await failed".into(),
                };
            }
            while !cancel.is_cancelled() {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
            }
            self.observed
                .store(true, std::sync::atomic::Ordering::Release);
            ConsentOutcome::Cancelled
        }
        fn withhold(&self, _: &SecretConsentRequest) -> ConsentOutcome {
            self.withdrawals
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            ConsentOutcome::Cancelled
        }
    }
    for fail in [false, true] {
        let transport = std::sync::Arc::new(Transport {
            entered: Default::default(),
            observed: Default::default(),
            withdrawals: Default::default(),
            fail,
        });
        let cancel = Cancellation::default();
        let stamp = serde_json::from_value(serde_json::json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"kind":"head","ref":"default-hold","scope_epoch":1,"owner_authorized":true})).unwrap();
        let request = SecretConsentRequest {
            scope: crate::secret::SecretScope::from_stamp(&stamp),
            project_root: "scope".into(),
            session: "hold".into(),
            label: "test".into(),
            request_id: "id".into(),
            statement_b64url: "statement".into(),
            expires_at_ms: None,
        };
        let waiter = tokio::spawn(transport.clone().wait(request, cancel.clone()));
        transport.entered.notified().await;
        if !fail {
            cancel.cancel();
        }
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), waiter)
            .await
            .unwrap()
            .unwrap();
        if fail {
            assert!(matches!(outcome, ConsentOutcome::Unavailable { .. }));
        } else {
            assert_eq!(outcome, ConsentOutcome::Cancelled);
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while !transport
                    .observed
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(
            transport
                .withdrawals
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
    }
}

struct Held {
    filed: mpsc::UnboundedSender<(String, oneshot::Sender<ConsentOutcome>)>,
    withdrawn: mpsc::UnboundedSender<(String, CancellationReason)>,
    detached: mpsc::UnboundedSender<String>,
}
impl SecretConsentTransport for Held {
    fn wait(
        self: Arc<Self>,
        request: SecretConsentRequest,
        cancel: Cancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ConsentOutcome> + Send>> {
        Box::pin(async move {
            let (answer, received) = oneshot::channel();
            self.filed
                .send((request.request_id.clone(), answer))
                .unwrap();
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.withdrawn.send((request.request_id, cancel.reason().unwrap())).unwrap();
                    ConsentOutcome::Cancelled
                }
                Ok(answer) = received => answer,
            }
        })
    }
    fn file(&self, _: &SecretConsentRequest) -> ConsentOutcome {
        unreachable!("the shared coordinator uses wait")
    }
    fn withhold(&self, _: &SecretConsentRequest) -> ConsentOutcome {
        unreachable!("the test wait records its own withdrawal")
    }
    fn detach(
        self: Arc<Self>,
        request: SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Detached> + Send>> {
        self.detached.send(request.request_id).unwrap();
        Box::pin(std::future::ready(Detached::Confirmed))
    }
}

struct Fixture {
    _lock: MutexGuard<'static, ()>,
    filed: mpsc::UnboundedReceiver<(String, oneshot::Sender<ConsentOutcome>)>,
    withdrawn: mpsc::UnboundedReceiver<(String, CancellationReason)>,
    detached: mpsc::UnboundedReceiver<String>,
}

impl Fixture {
    fn new() -> Self {
        let lock = TEST_TRANSPORT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (filed, filed_rx) = mpsc::unbounded_channel();
        let (withdrawn, withdrawn_rx) = mpsc::unbounded_channel();
        let (detached, detached_rx) = mpsc::unbounded_channel();
        install_transport(Some(Arc::new(Held {
            filed,
            withdrawn,
            detached,
        })));
        Self {
            _lock: lock,
            filed: filed_rx,
            withdrawn: withdrawn_rx,
            detached: detached_rx,
        }
    }

    async fn card(&mut self, request: &SecretConsentRequest) -> oneshot::Sender<ConsentOutcome> {
        let (id, answer) = self.filed.recv().await.unwrap();
        assert_eq!(id, request.request_id);
        answer
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        install_transport(None);
    }
}

fn request(index: usize, ttl_ms: u64) -> SecretConsentRequest {
    let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(serde_json::json!({
        "owner":{"kind":"reserved","module_id":"prefrontal"},
        "kind":"head", "ref":"cancel-cache", "scope_epoch":1, "owner_authorized":true
    }))
    .unwrap();
    SecretConsentRequest {
        scope: super::super::SecretScope::from_stamp(&stamp),
        project_root: "project".into(),
        session: "session".into(),
        label: "key".into(),
        request_id: format!("01HF7YAT{index:018}"),
        statement_b64url: "c3RhdGVtZW50".into(),
        expires_at_ms: Some(super::super::vault::now_ms() + ttl_ms),
    }
}

fn shared(request: &SecretConsentRequest) -> Arc<SharedCard> {
    CARDS.lock().unwrap()[&CardKey(request.scope.clone(), request.request_id.clone())].clone()
}

async fn hang_up<T>(caller: tokio::task::JoinHandle<T>) {
    caller.abort();
    assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
}

#[tokio::test(start_paused = true)]
async fn a_secret_retry_eight_seconds_after_a_sixty_second_hangup_joins_the_same_card() {
    let mut f = Fixture::new();
    let request = request(1, 600_000);
    let caller = tokio::spawn(wait_consent(request.clone()));
    let phone = f.card(&request).await;
    tokio::time::advance(Duration::from_secs(60)).await;
    hang_up(caller).await;
    tokio::time::advance(Duration::from_secs(8)).await;
    let mut retry_request = request.clone();
    let mut retry_stamp = request.scope.stamp().clone();
    retry_stamp.attributes.agent_id = Some("another-route-binding".into());
    retry_request.scope = SecretScope::from_stamp(&retry_stamp);
    let retry = tokio::spawn(wait_consent(retry_request));
    tokio::task::yield_now().await;
    assert_eq!(shared(&request).waiters.load(Ordering::Acquire), 1);
    assert!(
        f.withdrawn.try_recv().is_err(),
        "hang-up must not withdraw the card"
    );
    assert!(
        f.filed.try_recv().is_err(),
        "retry must not file a second card"
    );
    assert!(
        !retry.is_finished(),
        "the retry must still wait for the phone"
    );
    phone.send(ConsentOutcome::AnsweredOnce).unwrap();
    assert_eq!(retry.await.unwrap(), ConsentOutcome::AnsweredOnce);
}

#[tokio::test(start_paused = true)]
async fn secret_approval_and_denial_answered_without_a_client_are_cached_only_until_expiry() {
    let mut f = Fixture::new();
    for (index, answer) in [ConsentOutcome::AnsweredOnce, ConsentOutcome::Declined]
        .into_iter()
        .enumerate()
    {
        let request = request(index, 600_000);
        let caller = tokio::spawn(wait_consent(request.clone()));
        let phone = f.card(&request).await;
        let card = shared(&request);
        hang_up(caller).await;
        phone.send(answer.clone()).unwrap();
        let mut recorded = card.outcome.subscribe();
        assert_eq!(
            *recorded.wait_for(Option::is_some).await.unwrap(),
            Some(answer.clone())
        );
        assert_eq!(wait_consent(request.clone()).await, answer);
        assert!(f.filed.try_recv().is_err());
        assert!(f.withdrawn.try_recv().is_err());
        tokio::time::sleep_until(card.deadline + Duration::from_millis(1)).await;
        assert!(!CARDS
            .lock()
            .unwrap()
            .contains_key(&CardKey(request.scope, request.request_id)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_clientless_secret_card_is_withdrawn_at_the_vault_expiry_without_a_retry() {
    let mut f = Fixture::new();
    let request = request(1, 60_000);
    let caller = tokio::spawn(wait_consent(request.clone()));
    let _phone = f.card(&request).await;
    hang_up(caller).await;
    let card = shared(&request);
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(f.withdrawn.try_recv().is_err());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), f.withdrawn.recv())
            .await
            .expect("the vault deadline ends the phone hold")
            .unwrap(),
        (request.request_id, CancellationReason::Expired)
    );
    assert!(tokio::time::Instant::now() >= card.deadline);
}

const HOUR: Duration = Duration::from_secs(3_600);
const DAY_MS: u64 = 86_400_000;

fn is_listed(request: &SecretConsentRequest) -> bool {
    locked_cards().contains_key(&CardKey(request.scope.clone(), request.request_id.clone()))
}

#[tokio::test(start_paused = true)]
async fn a_card_stays_open_for_its_day_and_a_repeat_after_hours_gets_its_answer() {
    let mut f = Fixture::new();
    let request = request(1, DAY_MS);
    let caller = tokio::spawn(wait_consent(request.clone()));
    let phone = f.card(&request).await;
    hang_up(caller).await;
    assert_eq!(f.detached.recv().await.unwrap(), request.request_id);
    tokio::time::sleep(23 * HOUR).await;
    assert!(
        f.withdrawn.try_recv().is_err(),
        "nothing ends the card early"
    );
    let repeat = tokio::spawn(wait_consent(request.clone()));
    tokio::task::yield_now().await;
    assert!(
        f.filed.try_recv().is_err(),
        "the repeat waits for the same card"
    );
    phone.send(ConsentOutcome::Answered).unwrap();
    assert_eq!(repeat.await.unwrap(), ConsentOutcome::Answered);
    // The answer serves the commands that waited for it. A day of answers must
    // not pile up in memory.
    tokio::time::sleep(ANSWER_KEPT + Duration::from_secs(1)).await;
    assert!(!is_listed(&request));
}

#[tokio::test(start_paused = true)]
async fn a_card_ends_when_the_vault_says_after_a_day_at_most_and_after_ten_minutes_without_an_end()
{
    let mut f = Fixture::new();
    for (index, vault_end, lifetime) in [
        (1, Some(3 * 3_600_000), 3 * HOUR),
        (2, Some(3 * DAY_MS), 24 * HOUR),
        (3, None, Duration::from_secs(600)),
    ] {
        let mut request = request(index, 0);
        request.expires_at_ms = vault_end.map(|end| crate::secret::vault::now_ms() + end);
        let caller = tokio::spawn(wait_consent(request.clone()));
        let _phone = f.card(&request).await;
        tokio::time::sleep(lifetime - Duration::from_secs(5)).await;
        assert!(
            f.withdrawn.try_recv().is_err(),
            "{index}: open until its end"
        );
        let (id, reason) = tokio::time::timeout(Duration::from_secs(10), f.withdrawn.recv())
            .await
            .expect("the card ends")
            .unwrap();
        assert_eq!(
            (id, reason),
            (request.request_id, CancellationReason::Expired)
        );
        assert_eq!(caller.await.unwrap(), ConsentOutcome::Expired);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_leaves_secret_cards_open_and_has_their_answers_reported() {
    let mut f = Fixture::new();
    let left = request(1, DAY_MS);
    let caller = tokio::spawn(wait_consent(left.clone()));
    let _left_phone = f.card(&left).await;
    hang_up(caller).await;
    assert_eq!(f.detached.recv().await.unwrap(), left.request_id);
    let waiting = request(2, DAY_MS);
    let caller = tokio::spawn(wait_consent(waiting.clone()));
    let _waiting_phone = f.card(&waiting).await;

    shutdown().await;
    assert_eq!(caller.await.unwrap(), ConsentOutcome::Pending);
    assert_eq!(f.detached.recv().await.unwrap(), waiting.request_id);
    assert!(
        f.detached.try_recv().is_err(),
        "the service already knew that nobody waits for the first card"
    );
    assert!(
        f.withdrawn.try_recv().is_err(),
        "a withdrawn card would refuse every repeat until the vault's request ends"
    );
    assert!(CARDS.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn above_the_limit_aft_lets_go_of_the_oldest_unanswered_clientless_card_without_ending_it() {
    let mut f = Fixture::new();
    let first = request(0, DAY_MS);
    let live = tokio::spawn(wait_consent(first.clone()));
    let live_phone = f.card(&first).await;
    let answered = request(1, DAY_MS);
    let done = tokio::spawn(wait_consent(answered.clone()));
    f.card(&answered)
        .await
        .send(ConsentOutcome::Declined)
        .unwrap();
    assert_eq!(done.await.unwrap(), ConsentOutcome::Declined);

    let oldest = request(2, DAY_MS);
    let mut phones = Vec::new();
    for index in 2..=MAX_CLIENTLESS_CARDS + 2 {
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(index == 2 || is_listed(&oldest), "32 cards are kept");
        let request = request(index, DAY_MS);
        let caller = tokio::spawn(wait_consent(request.clone()));
        phones.push(f.card(&request).await);
        hang_up(caller).await;
    }
    assert!(!is_listed(&oldest));
    tokio::time::sleep(HOUR).await;
    assert!(
        f.withdrawn.try_recv().is_err(),
        "the card itself stays open"
    );
    let mut told = Vec::new();
    while let Ok(id) = f.detached.try_recv() {
        told.push(id);
    }
    assert_eq!(told.len(), MAX_CLIENTLESS_CARDS + 1, "each card once");
    assert!(told.contains(&oldest.request_id));
    assert!(phones[0].is_closed(), "AFT no longer waits for its answer");

    let repeat = tokio::spawn(wait_consent(oldest.clone()));
    f.card(&oldest)
        .await
        .send(ConsentOutcome::Answered)
        .unwrap();
    assert_eq!(repeat.await.unwrap(), ConsentOutcome::Answered);

    live_phone.send(ConsentOutcome::Answered).unwrap();
    assert_eq!(live.await.unwrap(), ConsentOutcome::Answered);
    assert_eq!(
        CARDS
            .lock()
            .unwrap()
            .values()
            .filter(|card| card.is_clientless())
            .count(),
        MAX_CLIENTLESS_CARDS
    );
}
