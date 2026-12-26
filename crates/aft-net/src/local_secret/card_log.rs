//! The log line for an approval card after which ssh, sudo or Git got nothing.
//!
//! Every value in the line is a fixed word or an id. No method takes a secret,
//! a host, a command or a path, so none of them can reach the log from here.

use super::refusal::{NothingGiven, Program, Refusal};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// Why a card gave nothing, also when the command reads no refusal about it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CardEnd {
    /// Filing the card failed. It may still be visible until it expires.
    NotFiled,
    Declined,
    Withdrawn,
    /// Nobody answered in time.
    Expired,
    /// The person said yes, but the yes ran out before it was used.
    ApprovalRanOut,
    /// The approval service answered a read of the card with an error.
    CardUnreadable,
    /// The answer isn't one of the choices that this card offered.
    AnswerInvalid,
    /// The approval service didn't confirm that it deleted the answer's typed text.
    AnswerNotReleased,
    /// The typed text couldn't be decrypted, or can't be used as this secret.
    TypedTextUnusable,
    /// The authorization scope that the card was asked for has ended.
    ScopeEnded,
    /// The connection to the approval service was lost, or AFT is stopping.
    RouteClosed,
    VaultUnreachable,
    /// The vault answered the approved request without giving the secret.
    VaultRefused,
    /// The user's ssh agent, key file or Git credential helper gave nothing.
    SourceFailed,
    /// The process that would receive the secret failed its check.
    ProcessUnverified,
    NotMaskable,
    /// Git's server couldn't be reached again after the approval.
    UpstreamUnreachable,
    /// sudo didn't start.
    StartFailed,
    /// sudo ended without asking for a password.
    NotAskedFor,
    TerminalRequired,
    OtherPrompt,
    HandoffFailed,
    StorageFailed,
    /// The command, its connection or its caller ended first.
    CommandEnded,
}

impl CardEnd {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFiled => "not_filed",
            Self::Declined => "declined",
            Self::Withdrawn => "withdrawn",
            Self::Expired => "expired",
            Self::ApprovalRanOut => "approval_ran_out",
            Self::CardUnreadable => "card_unreadable",
            Self::AnswerInvalid => "answer_invalid",
            Self::AnswerNotReleased => "answer_not_released",
            Self::TypedTextUnusable => "typed_text_unusable",
            Self::ScopeEnded => "scope_ended",
            Self::RouteClosed => "route_closed",
            Self::VaultUnreachable => "vault_unreachable",
            Self::VaultRefused => "vault_refused",
            Self::SourceFailed => "source_failed",
            Self::ProcessUnverified => "process_unverified",
            Self::NotMaskable => "not_maskable",
            Self::UpstreamUnreachable => "upstream_unreachable",
            Self::StartFailed => "start_failed",
            Self::NotAskedFor => "not_asked_for",
            Self::TerminalRequired => "terminal_required",
            Self::OtherPrompt => "other_prompt",
            Self::HandoffFailed => "handoff_failed",
            Self::StorageFailed => "storage_failed",
            Self::CommandEnded => "command_ended",
        }
    }

    /// The end that a refusal stands for.
    pub fn of(refusal: &Refusal<'_>) -> Self {
        match refusal {
            Refusal::SecretDeclined { .. } => Self::Declined,
            Refusal::SecretApprovalExpired { .. } => Self::Expired,
            Refusal::SecretCardLost => Self::RouteClosed,
            Refusal::SecretCallerUnverified { .. } | Refusal::SecretProgramNotServed { .. } => {
                Self::ProcessUnverified
            }
            Refusal::SecretNotMaskable => Self::NotMaskable,
            Refusal::SecretVaultFeatureOff { .. } | Refusal::SecretComputerRemoved => {
                Self::VaultRefused
            }
            Refusal::SudoRequiresTerminal => Self::TerminalRequired,
            Refusal::SudoNonPasswordPrompt => Self::OtherPrompt,
            Refusal::NothingGiven { reason, .. } => match reason {
                NothingGiven::CardWithdrawn => Self::Withdrawn,
                NothingGiven::AskerEnded => Self::ScopeEnded,
                NothingGiven::CardUnreadable => Self::CardUnreadable,
                NothingGiven::AnswerInvalid => Self::AnswerInvalid,
                NothingGiven::AnswerNotDeleted => Self::AnswerNotReleased,
                NothingGiven::ApprovalNotSaved => Self::StorageFailed,
                NothingGiven::ApprovalRanOut => Self::ApprovalRanOut,
                NothingGiven::RouteLost | NothingGiven::WaitInterrupted => Self::RouteClosed,
                NothingGiven::VaultSilent => Self::VaultUnreachable,
                NothingGiven::VaultRefused
                | NothingGiven::VaultRefusedUnasked
                | NothingGiven::VaultUnreadable
                | NothingGiven::VaultSavedNoCard
                | NothingGiven::TooManyOpen
                | NothingGiven::VaultHasNone
                | NothingGiven::VaultHasSeveral => Self::VaultRefused,
                NothingGiven::KeyFileLocked
                | NothingGiven::KeyFileUnsigned
                | NothingGiven::AgentGaveNothing
                | NothingGiven::SignatureInvalid
                | NothingGiven::HelperHasNoLogin => Self::SourceFailed,
                NothingGiven::ServerUnreachable => Self::UpstreamUnreachable,
                NothingGiven::HandoffFailed | NothingGiven::SudoOutputLost => Self::HandoffFailed,
                NothingGiven::SudoNotStarted | NothingGiven::SudoCommandChanged => {
                    Self::StartFailed
                }
                NothingGiven::SudoUnverified => Self::ProcessUnverified,
                NothingGiven::SudoPasswordUnusable => Self::TypedTextUnusable,
            },
            _ => Self::HandoffFailed,
        }
    }
}

/// Follows one card until its secret is handed over. The first recorded end
/// writes the line, and later ones are ignored. If every copy is dropped before
/// anything was recorded, the line says that the command ended.
///
/// The default value stands for "no card was asked" and never writes a line.
#[derive(Clone, Default)]
pub struct CardLog(Option<Arc<Entry>>);

struct Entry {
    program: Program,
    request_id: OnceLock<String>,
    task_id: OnceLock<String>,
    ended: AtomicBool,
}

impl CardLog {
    /// `task_id` is `None` for sudo, whose task starts after the approval.
    pub fn new(program: Program, task_id: Option<&str>) -> Self {
        let entry = Entry {
            program,
            request_id: OnceLock::new(),
            task_id: OnceLock::new(),
            ended: AtomicBool::new(false),
        };
        if let Some(task_id) = task_id {
            let _ = entry.task_id.set(task_id.to_owned());
        }
        Self(Some(Arc::new(entry)))
    }

    pub fn set_request(&self, request_id: &str) {
        if let Some(entry) = &self.0 {
            let _ = entry.request_id.set(request_id.to_owned());
        }
    }

    pub fn set_task(&self, task_id: &str) {
        if let Some(entry) = &self.0 {
            let _ = entry.task_id.set(task_id.to_owned());
        }
    }

    /// The command received what the card was for, so there is nothing to report.
    pub fn delivered(&self) {
        if let Some(entry) = &self.0 {
            entry.ended.store(true, Ordering::Release);
        }
    }

    /// Record an end that the command's result doesn't mention.
    pub fn ended(&self, end: CardEnd) {
        if let Some(entry) = &self.0 {
            entry.end(end, None);
        }
    }

    /// Record the end that a refusal stands for and return the refusal.
    pub fn refuse<'a>(&self, refusal: Refusal<'a>) -> Refusal<'a> {
        self.refused(CardEnd::of(&refusal), refusal)
    }

    /// Like [`Self::refuse`], for a refusal that several ends share.
    pub fn refused<'a>(&self, end: CardEnd, refusal: Refusal<'a>) -> Refusal<'a> {
        if let Some(entry) = &self.0 {
            entry.end(end, Some(refusal.code()));
        }
        refusal
    }
}

impl Entry {
    fn end(&self, end: CardEnd, code: Option<&'static str>) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        aft_base::slog_info!(
            "approval card gave nothing: reason={} code={} kind={} request_id={} task_id={}",
            end.as_str(),
            code.unwrap_or("none"),
            self.program.as_str(),
            id(&self.request_id),
            id(&self.task_id),
        );
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.end(CardEnd::CommandEnded, None);
    }
}

/// The approval service chooses request ids, so only a plain id is written.
fn id(value: &OnceLock<String>) -> &str {
    match value.get() {
        None => "none",
        Some(id)
            if (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte)) =>
        {
            id
        }
        Some(_) => "invalid",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::logging::capture_log_lines;

    #[test]
    fn a_card_writes_one_line_and_only_when_it_gave_nothing() {
        let (_, lines) = capture_log_lines(|| {
            let log = CardLog::new(Program::Ssh, Some("bash-1"));
            log.set_request("el_1");
            let copy = log.clone();
            let refusal = Refusal::SecretNotDelivered;
            assert_eq!(log.refused(CardEnd::SourceFailed, refusal), refusal);
            copy.ended(CardEnd::HandoffFailed);
        });
        assert_eq!(
            lines,
            ["INFO approval card gave nothing: reason=source_failed code=secret_not_delivered kind=ssh request_id=el_1 task_id=bash-1"]
        );

        let (_, lines) = capture_log_lines(|| {
            CardLog::new(Program::Git, None).delivered();
            CardLog::default().ended(CardEnd::Declined);
            drop(CardLog::default());
        });
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn a_card_that_nobody_ended_reports_the_end_of_its_command() {
        let (_, lines) = capture_log_lines(|| {
            let log = CardLog::new(Program::Sudo, None);
            log.set_task("bash-2");
            let copy = log.clone();
            drop(log);
            drop(copy);
        });
        assert_eq!(
            lines,
            ["INFO approval card gave nothing: reason=command_ended code=none kind=sudo request_id=none task_id=bash-2"]
        );
    }

    #[test]
    fn a_request_id_that_is_not_plain_is_not_repeated() {
        for request in ["", "el_1 password=x", "el_1\nfake line", &"x".repeat(129)] {
            let (_, lines) = capture_log_lines(|| {
                let log = CardLog::new(Program::Git, Some("bash-3"));
                log.set_request(request);
                log.ended(CardEnd::Expired);
            });
            assert_eq!(
                lines,
                ["INFO approval card gave nothing: reason=expired code=none kind=git request_id=invalid task_id=bash-3"]
            );
        }
    }

    #[test]
    fn a_refusal_names_the_end_it_stands_for() {
        for (refusal, reason, code) in [
            (
                Refusal::SecretCallerUnverified {
                    program: Program::Ssh,
                },
                "process_unverified",
                "secret_caller_unverified",
            ),
            (Refusal::SecretCardLost, "route_closed", "secret_card_lost"),
            (
                Refusal::SecretNotMaskable,
                "not_maskable",
                "secret_not_maskable",
            ),
            (
                Refusal::SudoNonPasswordPrompt,
                "other_prompt",
                "sudo_non_password_prompt",
            ),
            (
                Refusal::SudoRequiresTerminal,
                "terminal_required",
                "sudo_requires_terminal",
            ),
            (
                Refusal::SecretNotDelivered,
                "handoff_failed",
                "secret_not_delivered",
            ),
            (
                Refusal::nothing(Program::Sudo, NothingGiven::VaultSilent),
                "vault_unreachable",
                "secret_vault_silent",
            ),
            (
                Refusal::nothing(Program::Sudo, NothingGiven::AskerEnded),
                "scope_ended",
                "secret_asker_ended",
            ),
        ] {
            let (_, lines) =
                capture_log_lines(|| CardLog::new(Program::Sudo, None).refuse(refusal));
            assert_eq!(
                lines,
                [format!("INFO approval card gave nothing: reason={reason} code={code} kind=sudo request_id=none task_id=none")]
            );
        }
    }
}
