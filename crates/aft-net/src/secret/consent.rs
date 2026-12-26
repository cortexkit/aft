//! The secret consent entry point AFT's own tools dispatch to.
//!
//! A secret consent is not a filesystem permission. It is filed for every
//! eligible scope, including a bound codemode call, and it carries the vault's
//! own request id and statement so the phone screen can show what the vault
//! asked. Cingulate's allow alone grants nothing: the caller resolves again
//! afterwards, and only a vault grant allows a substitution.
//!
//! Secret questions share the Cingulate transport with filesystem permission
//! asks, but never become filesystem `AccessGrant`s. In particular, a bound
//! codemode call may ask about a secret under its head's authorization scope
//! even though it may not file a filesystem permission ask.

use crate::secret::SecretScope;

mod late_answer;
pub use late_answer::{CardHold, Detached};
pub(crate) use late_answer::{CardNow, OpenCard};

#[cfg(any(test, feature = "test-support"))]
pub static TEST_TRANSPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The consent kind a secret ask files under.
pub const SECRET_CONSENT_KIND: &str = "secret_use";

/// What the consent adapter is asked to file for one label.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretConsentRequest {
    /// The authorization scope the ask is filed under.
    pub scope: SecretScope,
    /// The originating route's project root, used only for the scoped transport.
    pub project_root: std::path::PathBuf,
    /// The originating route's session, used only for the scoped transport.
    pub session: String,
    /// The label the vault is waiting on.
    pub label: String,
    /// The vault's identifier for the pending decision.
    pub request_id: String,
    /// The vault's statement bytes, base64url without padding.
    pub statement_b64url: String,
    /// The vault's approval expiry for a shared card. Cingulate reads this
    /// from the signed statement instead of from a separate field.
    pub expires_at_ms: Option<u64>,
}

impl std::fmt::Debug for SecretConsentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretConsentRequest")
            .field("scope", &self.scope)
            .field("label", &self.label)
            .field("request_id", &self.request_id)
            .field("statement_b64url_len", &self.statement_b64url.len())
            .finish()
    }
}

/// What happened to a filed secret consent.
#[derive(Clone, PartialEq, Eq)]
pub enum ConsentOutcome {
    /// Cingulate allowed this request. Retry the vault once; only its release
    /// authorizes substitution.
    Answered,
    /// One-use approval. Preserve this distinction so a later card can be
    /// announced as replacing a consumed one-use approval.
    AnsweredOnce,
    Declined,
    Expired,
    /// The card was withdrawn; this is not a phone answer.
    Cancelled,
    /// The card was answered, but no trustworthy decision could be read.
    /// This must not be retained as a person's answer or a filing failure.
    Indeterminate,
    /// Nobody has answered yet, but this wait is over: the call's hold ended, or
    /// AFT let go of the card. The card stays open for the next call.
    Pending,
    /// The ask could not be filed or awaited: the call ends
    /// `access_unavailable`.
    Unavailable {
        /// Plain-text detail with no key material.
        detail: String,
    },
}

impl std::fmt::Debug for ConsentOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConsentOutcome::Answered => f.write_str("Answered"),
            ConsentOutcome::AnsweredOnce => f.write_str("AnsweredOnce"),
            ConsentOutcome::Declined => f.write_str("Declined"),
            ConsentOutcome::Expired => f.write_str("Expired"),
            ConsentOutcome::Cancelled => f.write_str("Cancelled"),
            ConsentOutcome::Indeterminate => f.write_str("Indeterminate"),
            ConsentOutcome::Pending => f.write_str("Pending"),
            ConsentOutcome::Unavailable { detail } => f
                .debug_struct("Unavailable")
                .field("detail", detail)
                .finish(),
        }
    }
}

/// What a dispatcher is asked to do with one secret consent.
///
/// This is the seam between the adapter and the transport: the dispatcher files
/// the ask through the daemon's Cingulate client and reports what happened.
/// The trait exists so the outcome table can be tested without a daemon, and
/// so a later transport shape changes only the installed dispatcher.
pub trait SecretConsentTransport: Send + Sync + 'static {
    /// Keep cleanup on the daemon runtime, not a command's short-lived proxy.
    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        None
    }
    /// Await one shared card. Production observes cancellation while awaiting
    /// the Cingulate consent service and withdraws while the route is still
    /// bound to the card's authorization scope.
    fn wait(
        self: std::sync::Arc<Self>,
        request: SecretConsentRequest,
        cancel: Cancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ConsentOutcome> + Send>> {
        Box::pin(async move {
            let worker = self.clone();
            let ask = request.clone();
            let held_cancel = cancel.clone();
            let held = tokio::task::spawn_blocking(move || {
                if held_cancel.is_cancelled() {
                    ConsentOutcome::Cancelled
                } else {
                    worker.hold(&ask, &held_cancel)
                }
            });
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => ConsentOutcome::Cancelled,
                result = held => result.unwrap_or(ConsentOutcome::Unavailable { detail: "Cingulate could not settle the secret-use card".into() }),
            };
            if matches!(
                outcome,
                ConsentOutcome::Cancelled
                    | ConsentOutcome::Unavailable { .. }
                    | ConsentOutcome::Indeterminate
            ) {
                let _ = tokio::task::spawn_blocking(move || self.withhold(&request)).await;
            }
            outcome
        })
    }
    /// File `request` and wait for the answer, or for the hold to end.
    fn file(&self, request: &SecretConsentRequest) -> ConsentOutcome;

    /// File once and wait for the answer or for `cancel`.
    fn hold(&self, request: &SecretConsentRequest, cancel: &Cancellation) -> ConsentOutcome {
        if cancel.is_cancelled() {
            ConsentOutcome::Cancelled
        } else {
            self.file(request)
        }
    }

    /// Settle a pending ask the call left behind.
    fn withhold(&self, request: &SecretConsentRequest) -> ConsentOutcome;

    /// Discard the transport's state for a card that AFT no longer waits for.
    fn forget(
        &self,
        _request: &SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }

    /// Tell the approval service that no command waits for this card any more,
    /// so that it writes a late answer into the chat, also when AFT isn't
    /// running then. This is one attempt with a time limit. A failure leaves
    /// the card as it is.
    fn detach(
        self: std::sync::Arc<Self>,
        _request: SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Detached> + Send>> {
        Box::pin(std::future::ready(Detached::Unsupported))
    }

    /// Take [`Self::detach`] back, because a command waits for the card again.
    fn wait_again(
        self: std::sync::Arc<Self>,
        _request: SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
}

/// The dispatcher installed for this process.
///
/// `None` means no secret consent transport is connected. A pending vault
/// answer then ends the call with `access_unavailable`, never a silent start.
static TRANSPORT: std::sync::LazyLock<
    std::sync::Mutex<Option<std::sync::Arc<dyn SecretConsentTransport>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Install the secret consent transport.
pub fn install_transport(transport: Option<std::sync::Arc<dyn SecretConsentTransport>>) {
    drop(replace_transport(transport));
}

fn replace_transport(transport: Option<std::sync::Arc<dyn SecretConsentTransport>>) -> Cards {
    let mut installed = TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cards = CARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *installed = transport;
    for card in cards.values().filter(|card| card.is_pending()) {
        card.let_go.notify_one();
    }
    std::mem::take(&mut *cards)
}

/// Let go of every open card before AFT stops. The cards stay open: the person's
/// answer goes to the chat, and a command that asks again after AFT's start gets
/// the same card, because the vault and the approval service both still know it.
pub async fn shutdown() {
    let cards = replace_transport(None);
    // Give all the calls to the approval service the same bounded window, rather
    // than waiting a separate RPC timeout for each card before the daemon exits.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for card in cards.values() {
            let mut outcome = card.outcome.subscribe();
            let _ = outcome.wait_for(Option::is_some).await;
        }
    })
    .await;
}

fn transport() -> Option<std::sync::Arc<dyn SecretConsentTransport>> {
    TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// File `request` and report what happened.
///
/// The caller has already decided the asking call is eligible, so the scope in
/// `request` is the one the daemon stamped.
pub fn file_consent(request: &SecretConsentRequest) -> ConsentOutcome {
    match transport() {
        Some(transport) => transport.file(request),
        None => ConsentOutcome::Unavailable {
            detail: "no secret consent transport is connected".into(),
        },
    }
}

/// Cancellation shared by a request's labels and its approval worker.
#[derive(Clone)]
pub struct Cancellation(tokio::sync::watch::Sender<Option<CancellationReason>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancellationReason {
    Expired,
    Cancelled,
}

impl CancellationReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }
}

impl Default for Cancellation {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(None).0)
    }
}
impl Cancellation {
    pub fn cancel(&self) {
        self.cancel_with_reason(CancellationReason::Cancelled);
    }
    pub fn cancel_with_reason(&self, reason: CancellationReason) {
        // Preserve the first cause when a deadline and a scope revocation race.
        self.0.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason);
                true
            } else {
                false
            }
        });
    }
    pub fn reason(&self) -> Option<CancellationReason> {
        *self.0.borrow()
    }
    pub fn is_cancelled(&self) -> bool {
        self.reason().is_some()
    }
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        loop {
            if receiver.borrow_and_update().is_some() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

// The vault deduplicates within the stamped authorization scope. Ending one
// run must not withdraw a card another run can use under that same authority.
#[derive(Clone)]
pub struct CardKey(pub SecretScope, pub String);

impl CardKey {
    fn identity(&self) -> (&str, &str, u64, &str) {
        (
            self.0.owner(),
            self.0.reference(),
            self.0.stamp().scope_epoch,
            &self.1,
        )
    }
}

impl PartialEq for CardKey {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for CardKey {}

impl std::hash::Hash for CardKey {
    fn hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
        std::hash::Hash::hash(&self.identity(), hasher);
    }
}

type Cards = std::collections::HashMap<CardKey, std::sync::Arc<SharedCard>>;

/// The most open cards that AFT keeps in memory while no command waits for them.
/// AFT lets go of the oldest one above that, and the card itself stays open.
const MAX_CLIENTLESS_CARDS: usize = 32;

/// Says in AFT's manifest that a card may stay open for a day. The vault sets a
/// longer time than ten minutes only when it sees this name: it gives the same
/// request again until that time is over, and the approval service then returns
/// the card it has. A card that AFT withdrew earlier would block the key until
/// then, so AFT withdraws an open card only when its chat has ended.
pub const CARD_DAY_CAPABILITY: &str = "secret-card-day/v1";

/// The longest that a card stays open, whatever the vault says.
pub const MAX_CARD_LIFETIME_MS: u64 = 86_400_000;
/// How long a card stays open if the vault doesn't say it.
const DEFAULT_CARD_LIFETIME_MS: u64 = 600_000;

/// How long AFT remembers an answer. A command that asks again gets it from the
/// vault, so this only serves the commands that waited for the same card.
const ANSWER_KEPT: std::time::Duration = std::time::Duration::from_secs(600);

/// When a card ends, for the end that the vault gave its request.
pub fn card_end_ms(vault_end_ms: Option<u64>, now_ms: u64) -> u64 {
    vault_end_ms
        .unwrap_or(now_ms.saturating_add(DEFAULT_CARD_LIFETIME_MS))
        .min(now_ms.saturating_add(MAX_CARD_LIFETIME_MS))
}

struct SharedCard {
    created: tokio::time::Instant,
    statement: String,
    expires: u64,
    deadline: tokio::time::Instant,
    outcome: tokio::sync::watch::Sender<Option<ConsentOutcome>>,
    outcome_code: std::sync::Mutex<Option<&'static str>>,
    /// Withdraws the card.
    cancel: Cancellation,
    /// Ends AFT's part in the card and leaves the card open.
    let_go: tokio::sync::Notify,
    waiters: std::sync::atomic::AtomicUsize,
    late: late_answer::LateAnswer,
}

impl SharedCard {
    fn is_pending(&self) -> bool {
        !self.cancel.is_cancelled() && self.outcome.borrow().is_none()
    }

    fn is_clientless(&self) -> bool {
        self.waiters.load(std::sync::atomic::Ordering::Acquire) == 0 && self.is_pending()
    }
}

/// The scope of a wait for a card that the vault filed itself. AFT holds no
/// card for it, but the scope still counts as waiting for a person, and the
/// scope's end stops the wait.
pub struct VaultCardScope {
    id: u64,
    cancel: Cancellation,
}

type VaultCardScopes =
    std::collections::HashMap<u64, (subc_protocol::scope::ScopeStamp, Cancellation)>;
static VAULT_CARD_SCOPES: std::sync::LazyLock<std::sync::Mutex<VaultCardScopes>> =
    std::sync::LazyLock::new(Default::default);

fn vault_card_scopes() -> std::sync::MutexGuard<'static, VaultCardScopes> {
    VAULT_CARD_SCOPES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl VaultCardScope {
    pub fn watch(scope: &SecretScope) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let watched = Self {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            cancel: Cancellation::default(),
        };
        vault_card_scopes().insert(watched.id, (scope.stamp().clone(), watched.cancel.clone()));
        scope_inventory_changed();
        watched
    }

    /// Resolves when the scope ended while the wait was running.
    pub async fn ended(&self) {
        self.cancel.cancelled().await;
    }
}

impl Drop for VaultCardScope {
    fn drop(&mut self) {
        vault_card_scopes().remove(&self.id);
        scope_inventory_changed();
    }
}

pub fn pending_scope_stamps() -> Vec<subc_protocol::scope::ScopeStamp> {
    let mut stamps: Vec<_> = CARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, card)| card.is_pending())
        .map(|(key, _)| key.0.stamp().clone())
        .collect();
    stamps.extend(vault_card_scopes().values().map(|(stamp, _)| stamp.clone()));
    stamps
}

pub fn revoke_scope(stamp: &subc_protocol::scope::ScopeStamp) {
    for (held, cancel) in vault_card_scopes().values() {
        if held.owner == stamp.owner
            && held.scope_ref == stamp.scope_ref
            && held.scope_epoch == stamp.scope_epoch
        {
            cancel.cancel();
        }
    }
    let cards = CARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (key, card) in cards.iter() {
        let held = key.0.stamp();
        if held.owner == stamp.owner
            && held.scope_ref == stamp.scope_ref
            && held.scope_epoch == stamp.scope_epoch
            && card.is_pending()
        {
            card.cancel.cancel();
        }
    }
}

pub fn record_outcome_code(scope: &SecretScope, request_id: &str, code: &str) {
    let cards = CARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(card) = cards.get(&CardKey(scope.clone(), request_id.to_owned())) {
        *card
            .outcome_code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(super::transport::diagnostics::safe_code(code));
    }
}
static CARDS: std::sync::LazyLock<std::sync::Mutex<Cards>> =
    std::sync::LazyLock::new(Default::default);

fn locked_cards() -> std::sync::MutexGuard<'static, Cards> {
    CARDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One command that waits for a card.
struct Waiter {
    card: std::sync::Arc<SharedCard>,
    request_id: String,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        // Joins and answer publication use the same lock, so a joining waiter
        // or a recorded answer rules out letting go of the card.
        let mut cards = locked_cards();
        let last = self
            .card
            .waiters
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1;
        if !self.card.is_pending() {
            return;
        }
        aft_base::slog_info!(
            "secret consent waiter dropped; card kept until expiry: request_id={:?} expires_at_ms={}",
            self.request_id,
            self.card.expires,
        );
        if last {
            let turn = late_answer::Turn::last_left(&self.card);
            let oldest = oldest_above_limit(&mut cards);
            drop(cards);
            turn.tell();
            if let Some(oldest) = oldest {
                oldest.let_go.notify_one();
            }
        }
    }
}

/// Take the oldest card without a waiting command out of the list if there are
/// more of them than AFT keeps.
fn oldest_above_limit(cards: &mut Cards) -> Option<std::sync::Arc<SharedCard>> {
    let clientless = || cards.iter().filter(|(_, card)| card.is_clientless());
    if clientless().count() <= MAX_CLIENTLESS_CARDS {
        return None;
    }
    let (key, _) = clientless().min_by_key(|(_, card)| card.created)?;
    let key = key.clone();
    cards.remove(&key)
}

fn scope_inventory_changed() {
    aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Parked);
}

async fn run_card(
    key: CardKey,
    card: std::sync::Arc<SharedCard>,
    transport: std::sync::Arc<dyn SecretConsentTransport>,
    request: SecretConsentRequest,
) {
    let mut wait = transport.clone().wait(request.clone(), card.cancel.clone());
    let answer = tokio::select! {
        biased;
        () = tokio::time::sleep_until(card.deadline) => {
            card.cancel.cancel_with_reason(CancellationReason::Expired);
            wait.await
        }
        answer = &mut wait => answer,
        () = card.let_go.notified() => {
            // The card may still be on its way to the approval service, so the
            // wait goes on until the service knows that nobody waits.
            let left = late_answer::Turn::last_left(&card).tell_that_all_left();
            let answer = tokio::select! {
                answer = &mut wait => answer,
                () = left => ConsentOutcome::Pending,
            };
            drop(wait);
            aft_base::slog_info!(
                "secret consent card stays open without AFT: request_id={:?} expires_at_ms={}",
                request.request_id,
                card.expires,
            );
            card.settle(answer);
            if !locked_cards().contains_key(&key) {
                transport.forget(&request).await;
            }
            return;
        }
    };
    // AFT withdraws a card when its time is over. To the command that waited,
    // that is a card nobody answered, not one that somebody took back.
    let expired = answer == ConsentOutcome::Cancelled
        && card.cancel.reason() == Some(CancellationReason::Expired);
    card.settle(if expired {
        ConsentOutcome::Expired
    } else {
        answer
    });
    let forget = tokio::time::Instant::now() + ANSWER_KEPT;
    tokio::time::sleep_until(forget.min(card.deadline)).await;
    let is_listed = |cards: &Cards| {
        cards
            .get(&key)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &card))
    };
    // A later card for the same request uses the same state of the transport.
    if is_listed(&locked_cards()) {
        transport.forget(&request).await;
        let mut cards = locked_cards();
        if is_listed(&cards) {
            cards.remove(&key);
        }
    }
}

#[rustfmt::skip]
aft_base::test_support_visibility! {
/// Each retry shares the recorded outcome of the secret-approval request
/// without blocking another vault lookup or counting another waiter's queue time.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn wait_consent(request: SecretConsentRequest) -> ConsentOutcome {
    wait_consent_with_code(request).await.0
}
}

/// Wait for the card of `request` together with every other command that needs
/// it. The card is filed if AFT doesn't hold it.
fn join(mut request: SecretConsentRequest) -> Result<Waiter, ConsentOutcome> {
    use std::collections::hash_map::Entry;
    let unavailable = |detail: &str| ConsentOutcome::Unavailable {
        detail: detail.into(),
    };
    let installed = TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(transport) = installed.clone() else {
        return Err(unavailable("no secret consent transport is connected"));
    };
    let now = super::vault::now_ms();
    let expires = card_end_ms(request.expires_at_ms, now);
    if expires <= now {
        return Err(ConsentOutcome::Expired);
    }
    request.expires_at_ms = Some(expires);
    let mut cards = locked_cards();
    cards.retain(|_, card| {
        card.waiters.load(std::sync::atomic::Ordering::Acquire) != 0
            || !matches!(
                &*card.outcome.borrow(),
                Some(ConsentOutcome::Unavailable { .. } | ConsentOutcome::Indeterminate)
            )
    });
    let key = CardKey(request.scope.clone(), request.request_id.clone());
    let mut joined = false;
    let card = match cards.entry(key.clone()) {
        Entry::Occupied(entry) => {
            let card = entry.get();
            if card.statement != request.statement_b64url {
                return Err(unavailable("Cingulate could not file the secret-use card"));
            }
            if tokio::time::Instant::now() >= card.deadline {
                return Err(ConsentOutcome::Expired);
            }
            if card.is_pending() {
                aft_base::slog_info!(
                    "secret consent retry attached to existing card: request_id={:?}",
                    request.request_id,
                );
                joined = true;
            }
            card.clone()
        }
        Entry::Vacant(entry) => {
            let runtime = transport
                .runtime()
                .unwrap_or_else(tokio::runtime::Handle::current);
            let created = tokio::time::Instant::now();
            let card = std::sync::Arc::new(SharedCard {
                created,
                statement: request.statement_b64url.clone(),
                expires,
                deadline: created + std::time::Duration::from_millis(expires - now),
                outcome: tokio::sync::watch::channel(None).0,
                outcome_code: Default::default(),
                cancel: Default::default(),
                let_go: Default::default(),
                waiters: Default::default(),
                late: late_answer::LateAnswer::new(request.clone(), transport.clone()),
            });
            entry.insert(card.clone());
            scope_inventory_changed();
            runtime.spawn(run_card(key, card.clone(), transport, request.clone()));
            card
        }
    };
    let first = card
        .waiters
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        == 0;
    let back = (joined && first).then(|| late_answer::Turn::first_back(&card));
    drop(cards);
    if let Some(back) = back {
        back.tell();
    }
    Ok(Waiter {
        card,
        request_id: request.request_id,
    })
}

pub(crate) async fn wait_consent_with_code(
    request: SecretConsentRequest,
) -> (ConsentOutcome, Option<&'static str>) {
    let waiter = match join(request) {
        Ok(waiter) => waiter,
        Err(outcome) => return (outcome, None),
    };
    let card = &waiter.card;
    let mut receiver = card.outcome.subscribe();
    loop {
        if let Some(answer) = receiver.borrow_and_update().clone() {
            let code = *card
                .outcome_code
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return (answer, code);
        }
        if receiver.changed().await.is_err() {
            return (
                ConsentOutcome::Unavailable {
                    detail: "Cingulate could not settle the secret-use card".into(),
                },
                None,
            );
        }
    }
}

/// Settle a pending secret ask.
pub fn withhold_consent(request: &SecretConsentRequest) -> ConsentOutcome {
    match transport() {
        Some(transport) => transport.withhold(request),
        None => ConsentOutcome::Unavailable {
            detail: "no secret consent transport is connected".into(),
        },
    }
}

/// The `consent.request` parameter shape a secret ask carries.
///
/// Cingulate renders the vault's statement, not filer-authored prose. Forward
/// exactly one item without decoding or re-encoding the statement; the daemon
/// carries the authorization stamp outside this body.
///
/// The body is exactly `{kind, secret_use}`: Cingulate decodes secret-use
/// filings with unknown fields refused (`envelope_invalid`), and sets the
/// card's expiry itself from the statements' `request_expires_at_ms`.
pub fn request_params(request: &SecretConsentRequest) -> serde_json::Value {
    serde_json::json!({
        "kind": SECRET_CONSENT_KIND,
        "secret_use": {
            "items": [{
                "request_id": request.request_id,
                "statement_b64url": request.statement_b64url,
            }],
        },
    })
}

#[cfg(test)]
#[path = "consent_cancel_tests.rs"]
mod cancellation_cache_tests;
