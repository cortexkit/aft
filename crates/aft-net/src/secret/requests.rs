//! Request-addressed vault use and shared, cancellable approval cards.

use super::consent::VaultCardScope;
use super::vault_card::{Step, VaultCardWait, VaultFault, ASK_INTERVAL};
use super::{
    ApiKeyTarget, ApprovalRequest, ConsentOutcome, SecretConsentRequest, SecretScope, SecretVault,
    UseAnswer,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

aft_base::test_support_visibility! {
/// How long one request waits for a person, independent of upstream network
/// deadlines. The card can stay open longer than that.
pub(crate) trait ApprovalClock: Send + Sync {
    fn deadline(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    /// Wall time, to compare with the expiry the vault gave its card.
    fn now_ms(&self) -> u64 {
        super::vault::now_ms()
    }
}
}
/// How long a wait looks for the target again before it gives up. It stays
/// below the 30 seconds without an ask after which the vault has the person's
/// answer reported to the chat, although this command still waits for it.
const RECONNECT_LIMIT: Duration = Duration::from_secs(15);

/// Which connection to the target the next ask needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Connection {
    /// A new one: the person's answer took an unknown time.
    New,
    /// The current one, unless it is closed or too old.
    Fresh,
}

/// How long one HTTP request waits for a person. The command's own time limit
/// can end the wait earlier, and the card stays open after both.
pub const PERSON_WAIT: Duration = Duration::from_secs(600);

struct WallClock;
impl ApprovalClock for WallClock {
    fn deadline(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(PERSON_WAIT))
    }
}

/// One absolute person-wait limit, shared by every label in an HTTP request.
pub(crate) struct RequestBudget {
    deadline: Pin<Box<dyn Future<Output = ()> + Send>>,
}
impl RequestBudget {
    pub(crate) async fn expired(&mut self) {
        self.deadline.as_mut().await;
    }
}
#[rustfmt::skip]
aft_base::test_support_visibility! {
#[derive(Clone, Copy, Debug)]
pub(crate) enum UseError {
    Declined,
    Expired,
    /// The wait was over before the person answered. The card stays open.
    StillOpen {
        /// The person's answer will come into the chat as a notice.
        notice: bool,
    },
    Cancelled,
    Unavailable,
    Indeterminate,
    InvalidPlan(&'static str),
    /// The vault released the key, but AFT can't use it, for example because
    /// AFT couldn't hide it in the command's output.
    KeyNotUsable,
    /// The released key is shorter than AFT can hide in the command's output.
    KeyTooShort,
    /// The host didn't answer when AFT connected again after the approval.
    HostNotReached,
    /// The vault asked for the same approval again after the person allowed it.
    NotReleased,
    /// Too many of the vault's cards are open, so it asks no more.
    TooManyOpen,
}
}

#[derive(Clone, Debug)]
pub(crate) struct ApprovalMetadata {
    /// Absent when the vault filed the card and didn't name it.
    pub(crate) request_id: Option<String>,
    pub(crate) outcome_code: Option<&'static str>,
    /// The vault filed the card, not AFT.
    pub(crate) filed_by_vault: bool,
}

/// Why a fetch was refused. A person's no and a missing answer read like the
/// lines below a command's output.
pub(crate) fn consent_failure_message(label: &str, host: &str, reason: UseError) -> String {
    use crate::secret_proxy::unfilled::{line, Cause};
    match reason {
        UseError::Declined => line(label, host, Cause::Declined, false),
        UseError::Expired => line(label, host, Cause::Expired, false),
        UseError::TooManyOpen => line(label, host, Cause::TooManyOpen, false),
        UseError::StillOpen { notice } => line(label, host, Cause::Open { notice }, false),
        UseError::Cancelled => format!("secret {label}: the request for {host} was cancelled; the request was not sent"),
        _ => format!("secret {label}: the approval request for {host} could not be filed; the request was not sent"),
    }
}

#[rustfmt::skip]
aft_base::test_support_visibility! {
/// Shared progress for sockets whose idle budget excludes approval waits.
#[derive(Default)]
pub(crate) struct RequestActivity {
    waiting: AtomicUsize,
    last_activity: Mutex<Option<tokio::time::Instant>>,
}
}
impl RequestActivity {
    aft_base::test_support_visibility! {
    pub(crate) fn begin_wait(&self) {
        self.waiting.fetch_add(1, Ordering::AcqRel);
    }
    }

    aft_base::test_support_visibility! {
    pub(crate) fn finish_wait(&self) {
        // Publish progress before the count can reach zero, so a socket never
        // resumes against the deadline from before the approval completed.
        self.record_activity();
        self.waiting.fetch_sub(1, Ordering::AcqRel);
    }
    }

    aft_base::test_support_visibility! {
    pub(crate) fn record_activity(&self) {
        let mut last = self
            .last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *last = Some(tokio::time::Instant::now());
    }
    }

    aft_base::test_support_visibility! {
    pub(crate) fn snapshot(&self) -> (bool, Option<tokio::time::Instant>) {
        // Read the count first: observing the last waiter leave also observes
        // its previously published completion timestamp.
        let waiting = self.waiting.load(Ordering::Acquire) != 0;
        let last = *self
            .last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (waiting, last)
    }
    }
}

aft_base::test_support_visibility! {
pub(crate) struct RequestSecrets {
    vault: Arc<dyn SecretVault>,
    scope: SecretScope,
    context: Option<(std::path::PathBuf, String)>,
    status: Mutex<BTreeMap<u64, Vec<String>>>,
    sequence: AtomicU64,
    clock: Arc<dyn ApprovalClock>,
    activity: Arc<RequestActivity>,
    once: Mutex<BTreeMap<String, bool>>,
    request_cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
}
struct Waiting<'a> {
    owner: &'a RequestSecrets,
    sequence: u64,
}
/// A wait for a card the vault filed: it is shown like every other wait, and
/// the end of its scope stops it.
struct VaultWaiting<'a> {
    _status: Waiting<'a>,
    scope: VaultCardScope,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.owner
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.sequence);
        self.owner.activity.finish_wait();
    }
}
impl RequestSecrets {
    #[rustfmt::skip]
    aft_base::test_support_visibility! {
    pub(crate) fn new(
        vault: Arc<dyn SecretVault>,
        scope: SecretScope,
        context: Option<(std::path::PathBuf, String)>,
    ) -> Self {
        Self {
            vault,
            scope,
            context,
            status: Mutex::default(),
            sequence: AtomicU64::new(1),
            clock: Arc::new(WallClock),
            activity: Arc::default(),
            once: Mutex::default(),
            request_cancelled: None,
        }
    }
    }

    pub(crate) fn with_request_cancellation(
        mut self,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.request_cancelled = Some(Arc::new(cancelled));
        self
    }

    fn cancelled(&self) -> bool {
        self.request_cancelled.as_ref().is_some_and(|check| check())
    }
    pub(crate) fn budget(&self) -> RequestBudget {
        RequestBudget {
            deadline: self.clock.deadline(),
        }
    }
    /// How many of the current uses wait for a person's answer.
    pub(crate) fn waiting(&self) -> usize {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
    #[rustfmt::skip]
    aft_base::test_support_visibility! {
    pub(crate) fn status(&self) -> Vec<String> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .flatten()
            .cloned()
            .collect()
    }
    }
    #[rustfmt::skip]
    aft_base::test_support_visibility! {
    pub(crate) fn activity(&self) -> Arc<RequestActivity> {
        self.activity.clone()
    }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_clock(mut self, clock: Option<Arc<dyn ApprovalClock>>) -> Self {
        if let Some(clock) = clock {
            self.clock = clock;
        }
        self
    }

    pub(crate) async fn ask(&self, label: &str, target: &ApiKeyTarget) -> UseAnswer {
        let (vault, scope, label, target) = (
            self.vault.clone(),
            self.scope.clone(),
            label.to_owned(),
            target.clone(),
        );
        let cancelled = self.request_cancelled.clone();
        tokio::task::spawn_blocking(move || {
            if cancelled.as_ref().is_some_and(|check| check()) {
                UseAnswer::Unavailable
            } else {
                vault.use_secret(&scope, &label, &target)
            }
        })
        .await
        .unwrap_or(UseAnswer::Unavailable)
    }

    /// Which services on other ports the named keys may go to.
    pub(crate) async fn port_targets(
        &self,
        names: &[String],
    ) -> Result<super::PortTargets, VaultFault> {
        let (vault, scope, names) = (self.vault.clone(), self.scope.clone(), names.to_vec());
        let ask = tokio::task::spawn_blocking(move || vault.port_targets(&scope, &names));
        match tokio::time::timeout(super::port_targets::TIMEOUT, ask).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) | Err(_) => Err(VaultFault::Transport),
        }
    }

    #[rustfmt::skip]
    aft_base::test_support_visibility! {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn approve(
        &self,
        label: &str,
        target: &ApiKeyTarget,
        pending: ApprovalRequest,
    ) -> Result<ConsentOutcome, UseError> {
        self.approve_with_metadata(label, target, pending, &|_| {})
            .await
    }
}

    fn begin_waiting(&self, label: &str, target: &ApiKeyTarget) -> Waiting<'_> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        self.activity.begin_wait();
        // Drop also runs when a client cancels, the command stops, or another
        // label refuses; none of those paths may leave a waiting status behind.
        let waiting = Waiting {
            owner: self,
            sequence,
        };
        let mut lines = vec![format!(
            "secret {label}: waiting for your approval for {} (requests wait up to 10 minutes)",
            target.host
        )];
        if self
            .once
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            == Some(&true)
        {
            lines.push(format!(
                "secret {label}: the approval covered one request; another card was sent"
            ));
        }
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(sequence, lines);
        waiting
    }

    /// Repeat an ask while the vault's own card is open: pause, then make sure
    /// that the target can take the key, because any ask can release it.
    async fn before_next_ask<F, Fut>(
        &self,
        waiting: Option<&VaultWaiting<'_>>,
        connect: &mut F,
    ) -> Result<(), UseError>
    where
        F: FnMut(Connection) -> Fut,
        Fut: Future<Output = Result<(), UseError>>,
    {
        let next = async {
            tokio::time::sleep(ASK_INTERVAL).await;
            // One failed connection during a long wait must not end it.
            let started = tokio::time::Instant::now();
            loop {
                if self.cancelled() {
                    return Err(UseError::Unavailable);
                }
                let left = RECONNECT_LIMIT.saturating_sub(started.elapsed());
                match tokio::time::timeout(left, connect(Connection::Fresh)).await {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(_)) if started.elapsed() + ASK_INTERVAL < RECONNECT_LIMIT => {
                        tokio::time::sleep(ASK_INTERVAL).await;
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err(UseError::HostNotReached),
                }
            }
        };
        match waiting {
            Some(waiting) => tokio::select! {
                biased;
                () = waiting.scope.ended() => Err(UseError::Cancelled),
                result = next => result,
            },
            None => next.await,
        }
    }

    async fn approve_with_metadata(
        &self,
        label: &str,
        target: &ApiKeyTarget,
        pending: ApprovalRequest,
        observe: &(impl Fn(Option<ApprovalMetadata>) + Sync),
    ) -> Result<ConsentOutcome, UseError> {
        let request_id = pending.request_id.clone();
        observe(Some(ApprovalMetadata {
            request_id: Some(request_id.clone()),
            outcome_code: None,
            filed_by_vault: false,
        }));
        let Some((project_root, session)) = &self.context else {
            return Err(UseError::Unavailable);
        };
        let _waiting = self.begin_waiting(label, target);
        let (answer, outcome_code) =
            super::consent::wait_consent_with_code(SecretConsentRequest {
                scope: self.scope.clone(),
                project_root: project_root.clone(),
                session: session.clone(),
                label: label.into(),
                request_id: pending.request_id,
                statement_b64url: pending.statement_b64url,
                expires_at_ms: Some(pending.expires_at_ms),
            })
            .await;
        let granted = matches!(
            answer,
            ConsentOutcome::Answered | ConsentOutcome::AnsweredOnce
        );
        observe((!granted).then_some(ApprovalMetadata {
            request_id: Some(request_id),
            outcome_code,
            filed_by_vault: false,
        }));
        match answer {
            ConsentOutcome::Answered | ConsentOutcome::AnsweredOnce => Ok(answer),
            ConsentOutcome::Declined => Err(UseError::Declined),
            ConsentOutcome::Expired => Err(UseError::Expired),
            ConsentOutcome::Cancelled => Err(UseError::Cancelled),
            ConsentOutcome::Pending => Err(UseError::StillOpen { notice: false }),
            ConsentOutcome::Indeterminate => Err(UseError::Indeterminate),
            _ => Err(UseError::Unavailable),
        }
    }

    /// The caller supplies a fresh verified connection before a releasing retry.
    /// No mutex is held while asking the vault or waiting for a person's answer.
    #[cfg(all(any(test, feature = "test-support"), unix))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn use_in_request<F, Fut>(
        &self,
        label: &str,
        target: &ApiKeyTarget,
        before_retry: F,
    ) -> Result<UseAnswer, UseError>
    where
        F: FnMut(Connection) -> Fut,
        Fut: Future<Output = Result<(), UseError>>,
    {
        self.use_planned_in_request(label, target, |_| Ok(()), |_| Ok(()), before_retry)
            .await
    }

    pub(crate) async fn use_planned_in_request<F, Fut, P, O>(
        &self,
        label: &str,
        target: &ApiKeyTarget,
        plan: P,
        observe: O,
        before_retry: F,
    ) -> Result<UseAnswer, UseError>
    where
        F: FnMut(Connection) -> Fut,
        Fut: Future<Output = Result<(), UseError>>,
        P: Fn(&str) -> Result<(), UseError>,
        O: Fn(&[u8]) -> Result<(), UseError>,
    {
        self.use_planned_with_metadata(label, target, plan, observe, before_retry, |_| {})
            .await
    }

    /// `metadata` gets the card this use waits for, or `None` once no card
    /// matters to it: a person allowed it, or the vault lost it.
    pub(crate) async fn use_planned_with_metadata<F, Fut, P, O, M>(
        &self,
        label: &str,
        target: &ApiKeyTarget,
        plan: P,
        observe: O,
        mut before_retry: F,
        metadata: M,
    ) -> Result<UseAnswer, UseError>
    where
        F: FnMut(Connection) -> Fut,
        Fut: Future<Output = Result<(), UseError>>,
        P: Fn(&str) -> Result<(), UseError>,
        O: Fn(&[u8]) -> Result<(), UseError>,
        M: Fn(Option<ApprovalMetadata>) + Sync,
    {
        let mut answered = std::collections::HashSet::new();
        let mut once = false;
        let mut vault_card = VaultCardWait::default();
        let mut waiting: Option<VaultWaiting<'_>> = None;
        let mut card_id = None;
        loop {
            if self.cancelled() {
                return Err(UseError::Unavailable);
            }
            let answer = match &waiting {
                Some(waiting) => tokio::select! {
                    biased;
                    () = waiting.scope.ended() => return Err(UseError::Cancelled),
                    answer = self.ask(label, target) => answer,
                },
                None => self.ask(label, target).await,
            };
            if self.cancelled() {
                return Err(UseError::Unavailable);
            }
            let step = match &answer {
                UseAnswer::CardFiled(card) => {
                    let step = vault_card.card(card, self.clock.now_ms());
                    if step == Step::AskAgain
                        && (waiting.is_none()
                            || (card.request_id.is_some() && card.request_id != card_id))
                    {
                        card_id.clone_from(&card.request_id);
                        let named = card_id
                            .as_ref()
                            .map_or(String::new(), |id| format!(" request_id={id:?}"));
                        aft_base::slog_info!("secret consent card filed by the vault{named}");
                        metadata(Some(ApprovalMetadata {
                            request_id: card_id.clone(),
                            outcome_code: None,
                            filed_by_vault: true,
                        }));
                    }
                    step
                }
                UseAnswer::Failed(fault) => vault_card.fault(fault),
                UseAnswer::Unavailable => vault_card.fault(&VaultFault::NoRoute),
                _ => Step::GiveUp,
            };
            match step {
                Step::AskAgain => {
                    if !vault_card.waiting() {
                        // The card is gone, so nobody is asked any more.
                        if waiting.take().is_some() {
                            card_id = None;
                            metadata(None);
                        }
                    } else if waiting.is_none() {
                        waiting = Some(VaultWaiting {
                            _status: self.begin_waiting(label, target),
                            scope: VaultCardScope::watch(&self.scope),
                        });
                    }
                    self.before_next_ask(waiting.as_ref(), &mut before_retry)
                        .await?;
                    continue;
                }
                Step::Declined => return Err(UseError::Declined),
                Step::Expired => return Err(UseError::Expired),
                Step::GiveUp => {}
            }
            let UseAnswer::ApprovalRequired(pending) = answer else {
                if let UseAnswer::Released(released) = &answer {
                    observe(released.material())?;
                    plan(&released.location)?;
                }
                if matches!(answer, UseAnswer::Released(_)) {
                    self.once
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(label.into(), once);
                    if waiting.is_some() {
                        metadata(None);
                    }
                }
                return Ok(answer);
            };
            // An allowed card that still cannot release fails closed, but only
            // recorded decline/expiry (or the request deadline) means denial.
            if !answered.insert(pending.request_id.clone()) {
                return Err(UseError::NotReleased);
            }
            // A pending statement already names the location. Check its plan
            // before asking the person or consuming a subsequent release.
            use base64::Engine;
            if let Ok(bytes) =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&pending.statement_b64url)
            {
                if let Ok(statement) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if let Some(location) = statement["use"]["location"].as_str() {
                        plan(location)?;
                    }
                }
            }
            if once {
                self.once
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(label.into(), true);
            }
            once = self
                .approve_with_metadata(label, target, pending, &metadata)
                .await?
                == ConsentOutcome::AnsweredOnce;
            before_retry(Connection::New).await?;
        }
    }
}
