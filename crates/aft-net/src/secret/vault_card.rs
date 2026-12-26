//! Waiting for an answer to an approval card that the vault filed itself.
//!
//! Such a vault answers `approval_required` without a statement, so there is
//! nothing for AFT to file. The only way to learn the person's answer is to
//! repeat the same request. This module decides what each repeated answer
//! means; the callers own the asking, the deadlines and the cancellation.

use super::wire::{FiledCard, RefusalReason, VaultError};
use std::time::Duration;
use tokio::time::Instant;

/// Says in AFT's manifest that keys, ssh, Git and sudo all understand a vault
/// that files its cards itself. The vault changes to that by itself when it
/// sees this name, so every one of those readers must stay in place.
pub const CAPABILITY: &str = "secret-use-fleet/v1";

/// The pause between two asks. Silence doesn't end a card: it stays open until
/// its own expiry, also after the command that asked has stopped. The person's
/// yes counts for the chat, the key and the key's destinations, so a later
/// command of the same chat can use it. After 30 seconds without an ask the
/// vault only has the answer reported to the chat, as nobody waits for it.
pub const ASK_INTERVAL: Duration = Duration::from_secs(2);

/// How long an open card survives a vault that gives no good answer, for
/// example because it restarts.
const WAITING_FAULT_LIMIT: Duration = Duration::from_secs(60);

/// How long AFT asks again while no card is open, for an error it doesn't know
/// that the vault calls transient and for a card the vault couldn't save.
const TRANSIENT_FAULT_LIMIT: Duration = Duration::from_secs(10);

/// The allowed difference between the vault's clock and this one.
const CLOCK_DIFFERENCE_MS: u64 = 5_000;

/// Why the vault gave no release and no card.
///
/// It holds only a checked error code or a fixed word, so it can be logged:
/// never a message, and never anything else a reply contained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultFault {
    /// The vault refused with an error of its own.
    Refused {
        /// The vault's code, already passed through [`super::wire::vault_code`].
        code: String,
        /// Whether the vault says that asking again can help.
        transient: bool,
        /// Why the vault files no card, when it says so.
        reason: Option<RefusalReason>,
    },
    /// The use needs a person's yes, but the vault couldn't save a card, so
    /// nobody will be asked.
    NoCardSaved,
    /// The reply doesn't match the contract.
    UnreadableReply,
    /// AFT couldn't reach the vault at all.
    NoRoute,
    /// The call to the vault failed or got no reply.
    Transport,
}

impl From<&VaultError> for VaultFault {
    fn from(error: &VaultError) -> Self {
        Self::Refused {
            code: super::wire::vault_code(&error.code).to_owned(),
            transient: error.is_transient(),
            reason: error.card_reason,
        }
    }
}

impl VaultFault {
    /// Tell an unreachable vault from a call that failed on its way. The
    /// transport's error text is only compared, never kept.
    pub fn from_transport(detail: &str) -> Self {
        if detail == super::transport::NO_ROUTE {
            Self::NoRoute
        } else {
            Self::Transport
        }
    }

    /// The word a log line carries for this fault.
    pub fn code(&self) -> &str {
        match self {
            Self::Refused { code, .. } => code,
            Self::NoCardSaved => "no_card_saved",
            Self::UnreadableReply => "unreadable_reply",
            Self::NoRoute => "no_route",
            Self::Transport => "transport",
        }
    }

    /// The vault asks no more, because too many of its cards are open. With a
    /// reason, the same code stands for a person's answer or the lack of one.
    pub fn too_many_open(&self) -> bool {
        matches!(self, Self::Refused { code, reason: None, .. } if code == "pending_limit")
    }

    fn may_pass(&self) -> bool {
        match self {
            Self::Refused { transient, .. } => *transient,
            Self::NoCardSaved | Self::UnreadableReply | Self::NoRoute | Self::Transport => true,
        }
    }

    fn may_pass_soon(&self) -> bool {
        match self {
            Self::NoCardSaved => true,
            Self::Refused {
                code, transient, ..
            } => *transient && code != "store_error",
            _ => false,
        }
    }
}

/// What the waiting request does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Send the same request again after [`ASK_INTERVAL`].
    AskAgain,
    /// The person said no.
    Declined,
    /// The card ended without an answer.
    Expired,
    /// Refuse with the vault's last answer.
    GiveUp,
}

/// What one request has seen while it repeats its question.
#[derive(Debug, Default)]
pub struct VaultCardWait {
    waiting: bool,
    last_card: Option<(String, Option<u64>)>,
    failing_since: Option<Instant>,
}

impl VaultCardWait {
    /// Whether a card is open, so that a person can answer this request.
    pub fn waiting(&self) -> bool {
        self.waiting
    }

    /// The vault says that a card is open.
    pub fn card(&mut self, card: &FiledCard, now_ms: u64) -> Step {
        self.waiting = true;
        self.failing_since = None;
        let Some(id) = &card.request_id else {
            return Step::AskAgain;
        };
        if let Some((open, expires)) = &self.last_card {
            // The first ask after a card's end files a new card. Before that
            // time a new id means that another command of the same chat used
            // up a one-time yes, so this request goes on with the new card.
            if open != id
                && expires
                    .is_some_and(|expires| now_ms.saturating_add(CLOCK_DIFFERENCE_MS) >= expires)
            {
                return Step::Expired;
            }
        }
        self.last_card = Some((id.clone(), card.expires_at_ms));
        Step::AskAgain
    }

    /// The vault gave no release and no card.
    pub fn fault(&mut self, fault: &VaultFault) -> Step {
        if self.waiting && *fault == VaultFault::NoCardSaved {
            // The card this request waited for is gone.
            self.waiting = false;
            self.failing_since = None;
        }
        if let VaultFault::Refused { code, reason, .. } = fault {
            if code == "pending_limit" {
                return match reason {
                    Some(RefusalReason::Declined) => Step::Declined,
                    Some(RefusalReason::Expired) => Step::Expired,
                    // Too many cards are open.
                    None => Step::GiveUp,
                };
            }
        }
        let limit = if self.waiting && fault.may_pass() {
            WAITING_FAULT_LIMIT
        } else if fault.may_pass_soon() {
            TRANSIENT_FAULT_LIMIT
        } else {
            return Step::GiveUp;
        };
        let since = *self.failing_since.get_or_insert_with(Instant::now);
        if since.elapsed() < limit {
            Step::AskAgain
        } else {
            Step::GiveUp
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn card(id: &str, expires: u64) -> FiledCard {
        FiledCard {
            request_id: Some(id.into()),
            expires_at_ms: Some(expires),
        }
    }

    fn refused(code: &str, transient: bool, reason: Option<RefusalReason>) -> VaultFault {
        VaultFault::Refused {
            code: code.into(),
            transient,
            reason,
        }
    }

    #[test]
    fn only_its_reason_tells_a_no_from_too_many_open_cards() {
        let limit = |reason| refused("pending_limit", true, reason);
        assert_eq!(
            VaultCardWait::default().fault(&limit(Some(RefusalReason::Declined))),
            Step::Declined
        );
        assert_eq!(
            VaultCardWait::default().fault(&limit(Some(RefusalReason::Expired))),
            Step::Expired
        );
        assert_eq!(VaultCardWait::default().fault(&limit(None)), Step::GiveUp);

        let mut wait = VaultCardWait::default();
        assert_eq!(wait.card(&card("a", HOUR), 0), Step::AskAgain);
        assert_eq!(wait.fault(&limit(None)), Step::GiveUp);
    }

    #[test]
    fn a_new_card_ends_the_wait_only_when_the_old_one_had_run_out() {
        let mut wait = VaultCardWait::default();
        assert_eq!(wait.card(&card("a", HOUR), 0), Step::AskAgain);
        assert_eq!(wait.card(&card("a", HOUR), HOUR + 1), Step::AskAgain);
        assert_eq!(
            wait.card(&card("b", 2 * HOUR), HOUR - CLOCK_DIFFERENCE_MS - 1),
            Step::AskAgain,
            "another command used up a one-time yes"
        );
        assert_eq!(
            wait.card(&card("c", 3 * HOUR), 2 * HOUR - CLOCK_DIFFERENCE_MS),
            Step::Expired
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_card_survives_a_minute_without_a_good_answer_and_a_new_request_does_not() {
        for fault in [
            VaultFault::Transport,
            VaultFault::NoRoute,
            VaultFault::UnreadableReply,
            refused("store_error", true, None),
            refused("grant_revocations_pending", true, None),
        ] {
            let mut wait = VaultCardWait::default();
            wait.card(&card("a", HOUR), 0);
            assert_eq!(wait.fault(&fault), Step::AskAgain);
            tokio::time::advance(Duration::from_secs(59)).await;
            assert_eq!(wait.fault(&fault), Step::AskAgain);
            // A good answer starts the minute again.
            wait.card(&card("a", HOUR), 0);
            tokio::time::advance(Duration::from_secs(30)).await;
            assert_eq!(wait.fault(&fault), Step::AskAgain);
            tokio::time::advance(Duration::from_secs(60)).await;
            assert_eq!(wait.fault(&fault), Step::GiveUp, "{fault:?}");
        }
        for fault in [
            VaultFault::Transport,
            VaultFault::NoRoute,
            VaultFault::UnreadableReply,
            refused("store_error", true, None),
            refused("not_found", false, None),
        ] {
            assert_eq!(VaultCardWait::default().fault(&fault), Step::GiveUp);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_transient_error_is_asked_again_for_ten_seconds() {
        let fault = refused("grant_revocations_pending", true, None);
        let mut wait = VaultCardWait::default();
        assert_eq!(wait.fault(&fault), Step::AskAgain);
        tokio::time::advance(Duration::from_secs(9)).await;
        assert_eq!(wait.fault(&fault), Step::AskAgain);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(wait.fault(&fault), Step::GiveUp);
        assert_eq!(
            VaultCardWait::default().fault(&refused("later_code", false, None)),
            Step::GiveUp
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_card_that_was_not_saved_ends_the_wait_after_ten_seconds() {
        let gone = VaultFault::NoCardSaved;
        for seen in [false, true] {
            let mut wait = VaultCardWait::default();
            if seen {
                wait.card(&card("a", HOUR), 0);
                // A restart just before must not shorten the ten seconds.
                assert_eq!(wait.fault(&VaultFault::Transport), Step::AskAgain);
                tokio::time::advance(Duration::from_secs(30)).await;
                assert!(wait.waiting());
            }
            assert_eq!(wait.fault(&gone), Step::AskAgain);
            assert!(!wait.waiting(), "nobody is asked");
            tokio::time::advance(Duration::from_secs(9)).await;
            assert_eq!(wait.fault(&gone), Step::AskAgain);
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(wait.fault(&gone), Step::GiveUp);
        }
        // A card that is saved after all is waited for like any other.
        let mut wait = VaultCardWait::default();
        assert_eq!(wait.fault(&gone), Step::AskAgain);
        assert_eq!(wait.card(&card("a", HOUR), 0), Step::AskAgain);
        assert!(wait.waiting());
    }

    #[test]
    fn a_permanent_refusal_ends_an_open_wait_at_once() {
        let mut wait = VaultCardWait::default();
        wait.card(&card("a", HOUR), 0);
        assert_eq!(
            wait.fault(&refused("secret_setup_incomplete", false, None)),
            Step::GiveUp
        );
    }
}
