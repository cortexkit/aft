//! What happens to an open card when the last command stops waiting for it.
//!
//! The card stays open, because the person's yes also counts for the chat's
//! next command. No command reads the answer then, so AFT tells the approval
//! service, and the service writes a late answer into the chat. A command that
//! waits for the card again takes this back.

use super::{
    join, locked_cards, scope_inventory_changed, CancellationReason, CardKey, ConsentOutcome,
    SecretConsentRequest, SecretConsentTransport, SharedCard, Waiter,
};
use crate::secret::SecretScope;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Counts as a command that waits for a card, for a caller that reads the answer
/// itself. When it goes, the card stays open like that of any other command that
/// ended: a late answer goes to the chat, and the end of the chat withdraws it.
pub struct CardHold(#[allow(dead_code)] Waiter);

impl CardHold {
    /// `None` if AFT has no connection to the approval service. The card is open
    /// then too, but nobody learns of a late answer.
    pub fn new(request: SecretConsentRequest) -> Option<Self> {
        join(request).ok().map(Self)
    }
}

/// What came of telling the approval service that nobody waits for a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detached {
    /// The service writes the person's answer into the chat.
    Confirmed,
    /// The person had just answered. This is that answer.
    Settled(ConsentOutcome),
    /// The service refused or didn't reply. It may have understood anyway.
    Failed,
    /// The service can't do this, so AFT didn't ask it.
    Unsupported,
}

/// Whether a notice about the person's answer will come into the chat.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Notice {
    No,
    /// The approval service hasn't confirmed it yet.
    Asking,
    Comes,
}

/// What the approval service was told last about the commands of a card.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Told {
    SomeoneWaits,
    NobodyWaits,
    Unknown,
}

pub(super) struct LateAnswer {
    /// The request that filed the card, so that later calls use its route.
    request: SecretConsentRequest,
    transport: Arc<dyn SecretConsentTransport>,
    /// The number goes up whenever the last command leaves or a first one
    /// comes back, so a slow reply can't change what is true by then.
    notice: Mutex<(u64, Notice)>,
    changed: Condvar,
    /// Held during a call, so that the service gets the calls in order.
    told: tokio::sync::Mutex<Told>,
}

impl LateAnswer {
    pub(super) fn new(
        request: SecretConsentRequest,
        transport: Arc<dyn SecretConsentTransport>,
    ) -> Self {
        Self {
            request,
            transport,
            notice: Mutex::new((0, Notice::No)),
            changed: Condvar::new(),
            told: tokio::sync::Mutex::new(Told::SomeoneWaits),
        }
    }

    fn notice(&self) -> std::sync::MutexGuard<'_, (u64, Notice)> {
        self.notice.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One change between "a command waits" and "nobody waits". However it ends,
/// a result that waits for [`Notice::Asking`] goes on.
pub(super) struct Turn {
    card: Arc<SharedCard>,
    number: u64,
    comes: bool,
}

impl Turn {
    /// The last command left the card. Call this with the card list locked, so
    /// that no other command can join in between.
    pub(super) fn last_left(card: &Arc<SharedCard>) -> Self {
        Self::start(card, Notice::Asking)
    }

    /// A command waits again for a card that nobody waited for.
    pub(super) fn first_back(card: &Arc<SharedCard>) -> Self {
        Self::start(card, Notice::No)
    }

    fn start(card: &Arc<SharedCard>, now: Notice) -> Self {
        let mut notice = card.late.notice();
        *notice = (notice.0 + 1, now);
        Self {
            card: card.clone(),
            number: notice.0,
            comes: false,
        }
    }

    /// Tell the approval service in the background.
    pub(super) fn tell(self) {
        let runtime = self
            .card
            .late
            .transport
            .runtime()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(runtime) = runtime {
            runtime.spawn(async move {
                let mut turn = self;
                turn.comes = turn.card.tell_approval_service(false).await;
            });
        }
    }

    /// Tell the approval service that nobody waits, although commands may still
    /// do so: AFT lets go of the card, so they won't get its answer.
    pub(super) async fn tell_that_all_left(mut self) {
        self.comes = self.card.tell_approval_service(true).await;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut notice = self.card.late.notice();
        if *notice == (self.number, Notice::Asking) {
            notice.1 = if self.comes {
                Notice::Comes
            } else {
                Notice::No
            };
            self.card.late.changed.notify_all();
        }
    }
}

impl SharedCard {
    /// Make the approval service's knowledge match the commands that wait now.
    /// `all_left` counts them as gone. Returns whether a notice will come.
    async fn tell_approval_service(&self, all_left: bool) -> bool {
        let late = &self.late;
        let mut told = late.told.lock().await;
        if !self.is_pending() {
            return false;
        }
        if !all_left && self.waiters.load(Ordering::Acquire) != 0 {
            if *told != Told::SomeoneWaits {
                late.transport
                    .clone()
                    .wait_again(late.request.clone())
                    .await;
                *told = Told::SomeoneWaits;
            }
            return false;
        }
        if *told == Told::NobodyWaits {
            return true;
        }
        match late.transport.clone().detach(late.request.clone()).await {
            Detached::Confirmed => {
                *told = Told::NobodyWaits;
                true
            }
            Detached::Settled(answer) => {
                self.settle(answer);
                false
            }
            Detached::Failed => {
                *told = Told::Unknown;
                false
            }
            Detached::Unsupported => false,
        }
    }

    /// Publish the card's outcome. The first one stands: the same answer can
    /// arrive from the wait for the card and from the end of that wait.
    pub(super) fn settle(&self, answer: ConsentOutcome) {
        {
            let _cards = locked_cards();
            self.outcome.send_if_modified(|outcome| {
                let first = outcome.is_none();
                if first {
                    *outcome = Some(answer);
                }
                first
            });
        }
        scope_inventory_changed();
    }
}

/// A card that AFT filed, as the lines about a command's keys see it.
#[derive(Clone)]
pub(crate) struct OpenCard(Arc<SharedCard>);

/// What a line can say about a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CardNow {
    Open {
        /// A notice about the person's answer will come.
        notice: bool,
    },
    Declined,
    Expired,
    /// The card was withdrawn, or nobody can say what became of it.
    Gone,
}

impl OpenCard {
    pub(crate) fn find(scope: &SecretScope, request_id: &str) -> Option<Self> {
        locked_cards()
            .get(&CardKey(scope.clone(), request_id.to_owned()))
            .cloned()
            .map(Self)
    }

    pub(crate) fn now(&self) -> CardNow {
        let card = &self.0;
        let outcome = card.outcome.borrow().clone();
        match outcome {
            // The person can allow the card in the same moment in which the
            // command ends. The request wasn't sent then either, and the right
            // step is the same: run the command again.
            None
            | Some(
                ConsentOutcome::Pending | ConsentOutcome::Answered | ConsentOutcome::AnsweredOnce,
            ) => match card.cancel.reason().filter(|_| outcome.is_none()) {
                Some(CancellationReason::Expired) => CardNow::Expired,
                Some(CancellationReason::Cancelled) => CardNow::Gone,
                None => CardNow::Open {
                    notice: card.late.notice().1 == Notice::Comes,
                },
            },
            Some(ConsentOutcome::Declined) => CardNow::Declined,
            Some(ConsentOutcome::Expired) => CardNow::Expired,
            Some(_) => CardNow::Gone,
        }
    }

    /// Wait until AFT knows whether a notice will come, but not longer than `limit`.
    pub(crate) fn wait_until_told(&self, limit: Duration) {
        let late = &self.0.late;
        let _ = late
            .changed
            .wait_timeout_while(late.notice(), limit, |notice| notice.1 == Notice::Asking);
    }
}

impl PartialEq for OpenCard {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OpenCard {}

impl std::fmt::Debug for OpenCard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.now().fmt(f)
    }
}
