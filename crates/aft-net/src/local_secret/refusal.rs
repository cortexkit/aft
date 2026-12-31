//! Approved notices for local secret delivery. No renderer accepts secret material.

use regex::Regex;
use std::sync::OnceLock;

// Shown instead of output AFT can't mask safely. Keep its text in one place.
pub const OUTPUT_WITHHELD_NOTICE: &str =
    "Output withheld: it could contain an approved secret that AFT can't mask safely here.";
pub(crate) const COMPUTER_REMOVED: &str = "This computer isn't in the person's CortexKit account any more, so saved keys given for all their computers can't be used here.";

#[path = "program_input_lines.rs"]
pub mod program_input;

/// The vault takes a limited number of open questions, for each chat and in all.
/// Its refusal doesn't say which limit was reached.
const TOO_MANY_OPEN: &str = "Too many questions about saved keys and logins are still open, so nothing was sent. Ask the person to answer or decline them, then try again.";

/// The program whose approval or caller check was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Program {
    Sudo,
    Ssh,
    Git,
    Door,
}

impl Program {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Ssh => "ssh",
            Self::Git => "git",
            Self::Door => "door",
        }
    }
}

/// Declaration order is the precedence when several shape checks fail.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SudoShapeReason {
    LongerCommand,
    VariablesOrSubstitutions,
    PrecedingAssignment,
    PreserveEnvironment,
    EnvironmentArgument,
    TimeoutWatchOrScript,
    NoCommand,
    UnsupportedOption,
}

impl SudoShapeReason {
    pub const ALL: [Self; 8] = [
        Self::LongerCommand,
        Self::VariablesOrSubstitutions,
        Self::PrecedingAssignment,
        Self::PreserveEnvironment,
        Self::EnvironmentArgument,
        Self::TimeoutWatchOrScript,
        Self::NoCommand,
        Self::UnsupportedOption,
    ];

    /// Select by the approved precedence, not the order the checks ran in.
    pub fn first_applicable(reasons: impl IntoIterator<Item = Self>) -> Option<Self> {
        reasons.into_iter().min()
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LongerCommand => "it is part of a longer command",
            Self::VariablesOrSubstitutions => "its arguments use variables or substitutions",
            Self::PrecedingAssignment => "it is preceded by a variable assignment",
            Self::PreserveEnvironment => "it uses -E or --preserve-env",
            Self::EnvironmentArgument => "it passes VAR=value",
            Self::TimeoutWatchOrScript => "it runs inside timeout, watch or script",
            Self::NoCommand => "it names no command",
            Self::UnsupportedOption => "it uses an option other than -u <account>",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SudoUnavailableReason {
    RemoteRun,
    InteractiveTerminal,
    BackgroundCommand,
    SecretPlaceholders,
    NoVerifiedAgentScope,
}

impl SudoUnavailableReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RemoteRun => "remote runs",
            Self::InteractiveTerminal => "interactive terminals",
            Self::BackgroundCommand => "background commands",
            Self::SecretPlaceholders => "commands with secret placeholders",
            Self::NoVerifiedAgentScope => "sessions AFT can't tie to an agent",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretRequestInvalidReason {
    WorkingFolderTooLong,
    SudoTextTooLong,
    SudoTextControlCharacters,
    VaultFormatRefused,
}

impl SecretRequestInvalidReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkingFolderTooLong => "the working folder path is over 1,024 bytes",
            Self::SudoTextTooLong => "the sudo purpose or expects text is over 512 bytes",
            Self::SudoTextControlCharacters => {
                "the sudo purpose or expects text holds control characters"
            }
            Self::VaultFormatRefused => "the vault refused the request's format",
        }
    }
}

/// Why the command got nothing although nobody declined: one entry for each way
/// in which an approval can end without a "no", and for each answer of the vault
/// that isn't a secret.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NothingGiven {
    CardWithdrawn,
    /// The authorization that the command ran under was revoked, because the agent,
    /// worker or program run that asked is over.
    AskerEnded,
    /// The approval service answered a read of the card with an error.
    CardUnreadable,
    /// The answer isn't one of the choices that this card offered.
    AnswerInvalid,
    /// The approval service didn't confirm that it deleted the answer's typed text.
    AnswerNotDeleted,
    /// AFT's own database couldn't record the card or its answer.
    ApprovalNotSaved,
    /// The person said yes, but the yes ran out before it was used.
    ApprovalRanOut,
    /// AFT is stopping or lost the approval service after the person's yes.
    RouteLost,
    /// AFT is stopping or lost the approval service before an answer to a card
    /// that stays open, because the vault still has its request.
    WaitInterrupted,
    /// The vault couldn't be reached for the approved request.
    VaultSilent,
    /// The vault answered the approved request without giving the secret.
    VaultRefused,
    /// The vault refused although AFT knows of no yes.
    VaultRefusedUnasked,
    VaultUnreadable,
    /// The vault needs a yes, but couldn't save the card that asks for it.
    VaultSavedNoCard,
    /// So many of the vault's questions wait for the person that it asks no more.
    TooManyOpen,
    VaultHasNone,
    VaultHasSeveral,
    KeyFileLocked,
    /// The key file was read or unlocked, but gave no signature.
    KeyFileUnsigned,
    AgentGaveNothing,
    /// The signature doesn't match the key and the login that ssh asked for.
    SignatureInvalid,
    HelperHasNoLogin,
    /// Git's server couldn't be reached again after the approval.
    ServerUnreachable,
    HandoffFailed,
    SudoNotStarted,
    /// The process that asked for the password isn't provably sudo alone.
    SudoUnverified,
    SudoPasswordUnusable,
    /// The command to start isn't the one that the person approved.
    SudoCommandChanged,
    /// AFT couldn't read sudo's messages any more after it sent the password.
    SudoOutputLost,
}

impl NothingGiven {
    const fn entry(self) -> (&'static str, &'static str) {
        match self {
            Self::CardWithdrawn => ("secret_card_withdrawn", "The approval card was withdrawn, so nothing was sent."),
            Self::AskerEnded => ("secret_asker_ended", "The Fonso or worker that asked has ended, so nothing was sent."),
            Self::CardUnreadable => ("secret_card_unreadable", "The approval service could not show AFT the card's answer, so nothing was sent; run the command again."),
            Self::AnswerInvalid => ("secret_answer_invalid", "AFT could not understand the card's answer, so nothing was sent; run the command again."),
            Self::AnswerNotDeleted => ("secret_answer_not_deleted", "The approval service did not confirm that it deleted the answer, so nothing was sent; run the command again."),
            Self::ApprovalNotSaved => ("secret_approval_not_saved", "AFT could not save the approval, so nothing was sent; run the command again."),
            Self::ApprovalRanOut => ("secret_approval_ran_out", "The approval ran out before it was used, so nothing was sent; run the command again."),
            Self::RouteLost => ("secret_route_lost", "AFT stopped or lost its connection after the approval, so nothing was sent; run the command again."),
            Self::WaitInterrupted => ("secret_wait_interrupted", "AFT stopped or lost its connection before an answer, so nothing was sent. The approval card stays open; run the command again."),
            Self::TooManyOpen => ("secret_too_many_open", TOO_MANY_OPEN),
            Self::VaultSilent => ("secret_vault_silent", "The vault did not answer after the approval, so nothing was sent; try again later."),
            Self::VaultRefused => ("secret_vault_refused", "The vault did not give the approved secret, so nothing was sent."),
            Self::VaultRefusedUnasked => ("secret_vault_refused", "The vault refused this request, so nothing was sent."),
            Self::VaultUnreadable => ("secret_vault_unreadable", "AFT could not understand the vault's answer, so nothing was sent; try again later."),
            Self::VaultSavedNoCard => ("secret_vault_saved_no_card", "The vault could not save an approval card, so nobody was asked and nothing was sent; try again later."),
            Self::VaultHasNone => ("secret_vault_has_none", "The vault has no saved secret for this request, so nothing was sent."),
            Self::VaultHasSeveral => ("secret_vault_has_several", "The vault has several saved secrets for this request, so nothing was sent."),
            Self::KeyFileLocked => ("ssh_key_file_locked", "The key file could not be unlocked, so nothing was sent; the passphrase may be wrong."),
            Self::KeyFileUnsigned => ("ssh_key_file_unsigned", "AFT could not sign with the key file, so nothing was sent."),
            Self::AgentGaveNothing => ("ssh_agent_gave_nothing", "The user's ssh agent gave no signature, so nothing was sent."),
            Self::SignatureInvalid => ("ssh_signature_invalid", "The signature for this login was not valid, so nothing was sent."),
            Self::HelperHasNoLogin => ("git_helper_has_no_login", "Git's credential helper has no login for this site, so nothing was sent."),
            Self::ServerUnreachable => ("git_server_unreachable", "The server could not be reached after the approval, so nothing was sent; run the command again."),
            Self::HandoffFailed => ("secret_handoff_failed", "AFT could not hand the secret to {program}, so nothing was sent; run the command again."),
            Self::SudoNotStarted => ("sudo_not_started", "sudo did not start, so nothing was sent; run the command again."),
            Self::SudoUnverified => ("sudo_unverified", "sudo did not pass AFT's process check, so it got no password; the command did not run."),
            Self::SudoPasswordUnusable => ("sudo_password_unusable", "The saved sudo password is too long or holds a line break, so nothing was sent."),
            Self::SudoCommandChanged => ("sudo_command_changed", "The command or its folder changed after the approval, so nothing was sent; run the command again."),
            Self::SudoOutputLost => ("sudo_output_lost", "AFT could no longer read sudo's output after it sent the password, so it stopped the command; part of it may have run."),
        }
    }
}

/// Only non-secret metadata belongs in a refusal, never a password, key or token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal<'a> {
    /// A person said no. Everything else that ends without a secret has its own
    /// refusal, so that the command never blames a person who didn't decline.
    SecretDeclined {
        program: Program,
    },
    /// `minutes` is how long the card was open for an answer.
    SecretApprovalExpired {
        program: Program,
        minutes: u64,
    },
    NothingGiven {
        program: Program,
        reason: NothingGiven,
    },
    SecretApprovalUnavailable,
    SecretComputerRemoved,
    SecretVaultFeatureOff {
        program: Program,
    },
    SecretNotDelivered,
    SecretNotMaskable,
    SecretCardLost,
    SecretCallerUnverified {
        program: Program,
    },
    GitInstallationUntrusted {
        path: &'a str,
    },
    GitSourceUnavailable,
    /// The command itself started the program that asked, but AFT answers only a process
    /// that is the one named here. `ssh-add` gets this, and so does an ssh from another
    /// installation than the one AFT verified. It says nothing about which program uses
    /// a connection that such a process has opened.
    SecretProgramNotServed {
        program: Program,
    },
    SecretCommandTooLong,
    SecretRequestInvalid {
        reason: SecretRequestInvalidReason,
    },
    SshTooOld,
    SshKeyTypeUnsupported {
        algorithm: &'a str,
    },
    SshForwardedRefused,
    SshAgentRequestRefused,
    /// `host` is `None` when AFT knows only that ssh gave up on some server.
    SshHostUnknown {
        host: Option<&'a str>,
    },
    SudoNotAvailableHere {
        reason: SudoUnavailableReason,
    },
    SudoUnsupportedOs,
    SudoFieldsUnexpected,
    SudoShapeRefused {
        reason: SudoShapeReason,
    },
    SudoFieldsMissing,
    SudoBinaryUntrusted {
        path: &'a str,
    },
    SudoPasswordRejected,
    SudoRequiresTerminal,
    SudoNonPasswordPrompt,
    SudoSelfAccount {
        account: &'a str,
    },
    SudoRootLeftRunning {
        pids: &'a [u32],
    },
    /// The offending environment variable's name only, never its value.
    SecretEnvReserved {
        name: &'a str,
    },
}

/// Append one of AFT's own lines to a command's output, above the list trailer
/// when the output ends with it.
pub fn append_ending_line(output: &mut String, line: &str, trailer: Option<&str>) {
    let suffix = trailer
        .filter(|suffix| output.ends_with(suffix))
        .unwrap_or("");
    let split = output.len() - suffix.len();
    let mut body = output[..split].trim_end_matches('\n').to_owned();
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(line);
    if !suffix.is_empty() {
        body.push('\n');
        body.push_str(suffix);
    }
    *output = body;
}

/// Persistable sudo outcomes contain refusal-code keys from `Refusal::entry`
/// and non-secret metadata, never secret material or peer-provided prose.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "code")]
pub enum SudoRefusal {
    #[serde(rename = "sudo_password_rejected")]
    PasswordRejected,
    #[serde(rename = "sudo_requires_terminal")]
    RequiresTerminal,
    #[serde(rename = "sudo_non_password_prompt")]
    NonPasswordPrompt,
    #[serde(rename = "secret_not_approved")]
    NotApproved {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        declined: bool,
    },
    #[serde(rename = "secret_approval_expired")]
    ApprovalExpired {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_answer: bool,
        /// How long the card was open, if that wasn't ten minutes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minutes: Option<u64>,
    },
    #[serde(rename = "secret_approval_unavailable")]
    ApprovalUnavailable,
    #[serde(rename = "not_found")]
    ComputerRemoved,
    #[serde(rename = "secret_card_lost")]
    CardLost,
    #[serde(rename = "secret_not_maskable")]
    NotMaskable,
    /// An AFT that doesn't know `reason` ignores it and can still read the task.
    #[serde(rename = "secret_not_delivered")]
    NotDelivered {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<NothingGiven>,
    },
    #[serde(rename = "secret_vault_feature_off")]
    VaultFeatureOff,
    #[serde(rename = "secret_command_too_long")]
    CommandTooLong,
    #[serde(rename = "secret_request_invalid")]
    RequestInvalid { reason: SecretRequestInvalidReason },
    #[serde(rename = "sudo_root_left_running")]
    RootLeftRunning { pids: Vec<u32> },
}

impl SudoRefusal {
    pub fn append_notice(&self, output: &mut String, trailer: Option<&str>) {
        append_ending_line(output, &self.render(), trailer);
    }
    pub fn render(&self) -> String {
        self.refusal().render_for(Program::Sudo)
    }
    pub fn from_refusal(refusal: Refusal<'_>) -> Self {
        match refusal {
            Refusal::SudoPasswordRejected => Self::PasswordRejected,
            Refusal::SudoRequiresTerminal => Self::RequiresTerminal,
            Refusal::SudoNonPasswordPrompt => Self::NonPasswordPrompt,
            Refusal::SecretDeclined { .. } => Self::NotApproved { declined: true },
            Refusal::SecretApprovalExpired { minutes, .. } => Self::ApprovalExpired {
                no_answer: true,
                minutes: (minutes != 10).then_some(minutes),
            },
            Refusal::NothingGiven { reason, .. } => Self::NotDelivered {
                reason: Some(reason),
            },
            Refusal::SecretApprovalUnavailable => Self::ApprovalUnavailable,
            Refusal::SecretComputerRemoved => Self::ComputerRemoved,
            Refusal::SecretCardLost => Self::CardLost,
            Refusal::SecretNotMaskable => Self::NotMaskable,
            Refusal::SecretVaultFeatureOff { .. } => Self::VaultFeatureOff,
            Refusal::SecretCommandTooLong => Self::CommandTooLong,
            Refusal::SecretRequestInvalid { reason } => Self::RequestInvalid { reason },
            _ => Self::NotDelivered { reason: None },
        }
    }
    pub fn refusal(&self) -> Refusal<'_> {
        let nothing = |reason| Refusal::nothing(Program::Sudo, reason);
        match self {
            Self::PasswordRejected => Refusal::SudoPasswordRejected,
            Self::RequiresTerminal => Refusal::SudoRequiresTerminal,
            Self::NonPasswordPrompt => Refusal::SudoNonPasswordPrompt,
            Self::NotApproved { declined: true } => Refusal::SecretDeclined {
                program: Program::Sudo,
            },
            // Older versions also stored this when nobody had declined: the
            // vault gave nothing for an approved command.
            Self::NotApproved { declined: false } => nothing(NothingGiven::VaultRefused),
            Self::ApprovalExpired {
                no_answer: true,
                minutes,
            } => Refusal::SecretApprovalExpired {
                program: Program::Sudo,
                minutes: minutes.unwrap_or(10),
            },
            // Older versions stored this when a yes ran out before its use.
            Self::ApprovalExpired {
                no_answer: false, ..
            } => nothing(NothingGiven::ApprovalRanOut),
            Self::ApprovalUnavailable => Refusal::SecretApprovalUnavailable,
            Self::ComputerRemoved => Refusal::SecretComputerRemoved,
            Self::CardLost => Refusal::SecretCardLost,
            Self::NotMaskable => Refusal::SecretNotMaskable,
            Self::NotDelivered { reason: None } => Refusal::SecretNotDelivered,
            Self::NotDelivered {
                reason: Some(reason),
            } => nothing(*reason),
            Self::VaultFeatureOff => Refusal::SecretVaultFeatureOff {
                program: Program::Sudo,
            },
            Self::CommandTooLong => Refusal::SecretCommandTooLong,
            Self::RequestInvalid { reason } => Refusal::SecretRequestInvalid { reason: *reason },
            Self::RootLeftRunning { pids } => Refusal::SudoRootLeftRunning { pids },
        }
    }
}

impl Refusal<'_> {
    pub const fn nothing(program: Program, reason: NothingGiven) -> Self {
        Self::NothingGiven { program, reason }
    }

    /// The single code-to-text table for every local-secret refusal. The texts
    /// say "nothing was sent"; `render` changes that for sudo.
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::SecretDeclined { .. } => ("secret_not_approved", "The user declined the {program} request; nothing was sent."),
            Self::SecretApprovalExpired { .. } => ("secret_approval_expired", "No answer to the {program} request within {time}; nothing was sent."),
            Self::NothingGiven { reason, .. } => reason.entry(),
            Self::SecretApprovalUnavailable => ("secret_approval_unavailable", "The approval service is not reachable, so nothing was sent; try again later."),
            Self::SecretComputerRemoved => ("not_found", COMPUTER_REMOVED),
            Self::SecretVaultFeatureOff { .. } => ("secret_vault_feature_off", "The credential vault has local secrets for {program} turned off, so nothing was sent; the user can turn it on with `ck auth secret local-programs`."),
            Self::SecretNotDelivered => ("secret_not_delivered", "The typed secret could not be read, so nothing was sent; run the command again."),
            Self::SecretNotMaskable => ("secret_not_maskable", "AFT could not hide this secret in the command's output, so nothing was sent."),
            Self::SecretCardLost => ("secret_card_lost", "The approval card closed before an answer (AFT stopped or lost its connection); run the command again."),
            Self::SecretCallerUnverified { .. } => ("secret_caller_unverified", "{program} asked for a secret from outside this command's process session, so nothing was sent."),
            Self::GitInstallationUntrusted { .. } => ("git_installation_untrusted", if cfg!(target_os = "macos") {
                "AFT doesn't give a sign-in to this Git ({path}). Use the Git from Apple, Homebrew or Xcode."
            } else {
                "AFT doesn't give a sign-in to this Git ({path}). Use the Git that your system installed."
            }),
            Self::GitSourceUnavailable => ("git_source_unavailable", "AFT found no Git that it may run itself to fetch your login. Install Apple's Command Line Tools with \"xcode-select --install\", then run the command again."),
            Self::SecretProgramNotServed { .. } => ("secret_caller_unverified", "{program} asked for a secret from outside this command's process session, so nothing was sent."),
            Self::SecretCommandTooLong => ("secret_command_too_long", "The command is too long to show on an approval card (over 2,048 bytes); the command did not run."),
            Self::SecretRequestInvalid { .. } => ("secret_request_invalid", "AFT could not build a valid approval request ({reason}); nothing was sent."),
            Self::SshTooOld => ("ssh_too_old", "This ssh is older than OpenSSH 8.9 and can't report the server it logs in to, so AFT sent no signature."),
            Self::SshKeyTypeUnsupported { .. } => ("ssh_key_type_unsupported", SSH_KEY_TYPE_UNSUPPORTED),
            Self::SshForwardedRefused => ("ssh_forwarded_refused", "A signature request came through a forwarded agent connection, so AFT refused it."),
            Self::SshAgentRequestRefused => ("ssh_agent_request_refused", "The command asked AFT's ssh agent to add, remove or lock keys; it only lists keys and signs logins."),
            Self::SshHostUnknown { .. } => ("ssh_host_unknown", "ssh is logging in to a server this computer does not know ({host}), so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too."),
            Self::SudoNotAvailableHere { .. } => ("sudo_not_available_here", "sudo with an approved password is not available for {reason}; the command did not run."),
            Self::SudoUnsupportedOs => ("sudo_unsupported_os", "sudo with an approved password is not supported on Windows; the command did not run."),
            Self::SudoFieldsUnexpected => ("sudo_fields_unexpected", "The `sudo` parameter is only for commands that run sudo; the command did not run."),
            Self::SudoShapeRefused { .. } => ("sudo_shape_refused", "sudo must be the whole command: one plain sudo word with literal arguments ({reason}); the command did not run."),
            Self::SudoFieldsMissing => ("sudo_fields_missing", "A sudo command needs the `sudo` parameter (purpose, expects, undoable); the command did not run."),
            Self::SudoBinaryUntrusted { .. } => ("sudo_binary_untrusted", "This computer's sudo at {path} is not the system's root-owned sudo, so AFT gave it no password; the command did not run."),
            Self::SudoPasswordRejected => ("sudo_password_rejected", "sudo did not accept the password, and AFT does not try again; the command did not run."),
            Self::SudoRequiresTerminal => ("sudo_requires_terminal", "This computer's sudo requires a terminal, so AFT can't run approved sudo commands here; the command did not run."),
            Self::SudoNonPasswordPrompt => ("sudo_non_password_prompt", "sudo asked for something other than the password, such as a code or PIN, which AFT can't answer; the command did not run."),
            Self::SudoSelfAccount { .. } => ("sudo_self_account", "sudo -u {account} names your own account, so it gains nothing; run the command without sudo."),
            Self::SudoRootLeftRunning { .. } => ("sudo_root_left_running", "Root processes started by this sudo command are still running: {pids}."),
            Self::SecretEnvReserved { .. } => ("secret_env_reserved", "{NAME} is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."),
        }
    }

    pub fn code(&self) -> &'static str {
        self.entry().0
    }

    /// Render one notice without a trailing newline or additional wrapper text.
    /// The refusals without a program use ssh's and Git's wording; a sudo
    /// command needs [`Self::render_for`].
    pub fn render(&self) -> String {
        match self {
            Self::SecretDeclined { program }
            | Self::SecretApprovalExpired { program, .. }
            | Self::NothingGiven { program, .. }
            | Self::SecretVaultFeatureOff { program } => self.render_for(*program),
            _ => self.text(),
        }
    }

    /// The notice for a command of `program`. A sudo command isn't sent
    /// anywhere, it runs, so its notices end with that.
    pub fn render_for(&self, program: Program) -> String {
        let text = self.text();
        match program {
            Program::Sudo => text.replace("nothing was sent", "the command did not run"),
            Program::Ssh | Program::Git | Program::Door => text,
        }
    }

    fn text(&self) -> String {
        let template = self.entry().1;
        match self {
            Self::SecretDeclined { program }
            | Self::NothingGiven { program, .. }
            | Self::SecretCallerUnverified { program }
            | Self::SecretProgramNotServed { program }
            | Self::SecretVaultFeatureOff { program } => {
                template.replace("{program}", program.as_str())
            }
            Self::SecretApprovalExpired { program, minutes } => {
                let (count, unit) = match minutes {
                    0..60 => (*minutes, "minute"),
                    _ => ((minutes + 30) / 60, "hour"),
                };
                let plural = if count == 1 { "" } else { "s" };
                template
                    .replace("{program}", program.as_str())
                    .replace("{time}", &format!("{count} {unit}{plural}"))
            }
            Self::SecretRequestInvalid { reason } => template.replace("{reason}", reason.as_str()),
            Self::SshHostUnknown { host: Some(host) } => template.replace("{host}", host),
            Self::SshHostUnknown { host: None } => template.replace(" ({host})", ""),
            Self::SshKeyTypeUnsupported { algorithm } => {
                template.replace("{algorithm}", &escape_env_name(algorithm))
            }
            Self::SudoNotAvailableHere { reason } => template.replace("{reason}", reason.as_str()),
            Self::SudoShapeRefused { reason } => template.replace("{reason}", reason.as_str()),
            Self::SudoBinaryUntrusted { path } => template.replace("{path}", path),
            Self::GitInstallationUntrusted { path } => {
                template.replace("{path}", &escape_env_name(path))
            }
            Self::SudoSelfAccount { account } => {
                template.replace("{account}", &escape_env_name(account))
            }
            Self::SudoRootLeftRunning { pids } => {
                let mut pids = pids.to_vec();
                pids.sort_unstable();
                let pids = pids
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                template.replace("{pids}", &pids)
            }
            Self::SecretEnvReserved { name } => template.replace("{NAME}", &escape_env_name(name)),
            Self::SecretApprovalUnavailable
            | Self::SecretComputerRemoved
            | Self::SecretNotDelivered
            | Self::SecretNotMaskable
            | Self::SecretCardLost
            | Self::GitSourceUnavailable
            | Self::SecretCommandTooLong
            | Self::SshTooOld
            | Self::SshForwardedRefused
            | Self::SshAgentRequestRefused
            | Self::SudoUnsupportedOs
            | Self::SudoFieldsUnexpected
            | Self::SudoFieldsMissing
            | Self::SudoRequiresTerminal
            | Self::SudoNonPasswordPrompt
            | Self::SudoPasswordRejected => template.to_owned(),
        }
    }
}

// Its own refusal: unsupported cryptography is not a process-session failure or a
// failure to read a typed secret.
const SSH_KEY_TYPE_UNSUPPORTED: &str =
    "AFT's ssh agent doesn't support this key type ({algorithm}), so nothing was signed.";

fn escape_env_name(name: &str) -> String {
    static CONTROL_OR_FORMAT: OnceLock<Regex> = OnceLock::new();
    let control_or_format = CONTROL_OR_FORMAT.get_or_init(|| {
        // Zl and Zp too: they render as line breaks in the agent's reply.
        Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("valid Unicode category pattern")
    });
    if !control_or_format.is_match(name) {
        return name.to_owned();
    }

    let mut escaped = String::from("$'");
    for ch in name.chars() {
        let mut utf8 = [0; 4];
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            ch if control_or_format.is_match(ch.encode_utf8(&mut utf8)) => {
                let scalar = ch as u32;
                if scalar <= 0x7f {
                    escaped.push_str(&format!("\\x{scalar:02x}"));
                } else if scalar <= 0xffff {
                    escaped.push_str(&format!("\\u{scalar:04x}"));
                } else {
                    escaped.push_str(&format!("\\U{scalar:08x}"));
                }
            }
            ch => escaped.push(ch),
        }
    }
    escaped.push('\'');
    escaped
}

/// Distinct rendered notices in first-occurrence order, for the bash notice path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RefusalLines {
    lines: Vec<String>,
    unknown_server: bool,
}

impl RefusalLines {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, refusal: Refusal<'_>) {
        self.unknown_server |= matches!(refusal, Refusal::SshHostUnknown { .. });
        let line = refusal.render();
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Whether a line already says that ssh was logging in to an unknown server.
    pub fn say_unknown_server(&self) -> bool {
        self.unknown_server
    }

    pub fn into_lines(self) -> Vec<String> {
        self.lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_ssh_key_type_pins_text_and_escapes_controls() {
        let refusal = Refusal::SshKeyTypeUnsupported {
            algorithm: "ssh-dss",
        };
        assert_eq!(refusal.code(), "ssh_key_type_unsupported");
        assert_eq!(
            refusal.render(),
            "AFT's ssh agent doesn't support this key type (ssh-dss), so nothing was signed."
        );
        assert_eq!(Refusal::SshKeyTypeUnsupported { algorithm: "sk-\n\u{202e}key" }.render(), "AFT's ssh agent doesn't support this key type ($'sk-\\x0a\\u202ekey'), so nothing was signed.");
    }

    macro_rules! golden {
        ($name:ident, $refusal:expr, $code:literal, $line:literal) => {
            #[test]
            fn $name() {
                let refusal = $refusal;
                assert_eq!(refusal.code().as_bytes(), $code.as_bytes());
                assert_eq!(refusal.render().as_bytes(), $line.as_bytes());
            }
        };
    }

    golden!(
        ssh_declined,
        Refusal::SecretDeclined {
            program: Program::Ssh
        },
        "secret_not_approved",
        "The user declined the ssh request; nothing was sent."
    );
    golden!(
        sudo_declined,
        Refusal::SecretDeclined {
            program: Program::Sudo
        },
        "secret_not_approved",
        "The user declined the sudo request; the command did not run."
    );
    golden!(
        sudo_expired,
        Refusal::SecretApprovalExpired {
            program: Program::Sudo,
            minutes: 9
        },
        "secret_approval_expired",
        "No answer to the sudo request within 9 minutes; the command did not run."
    );
    golden!(
        a_card_that_was_open_for_one_minute,
        Refusal::SecretApprovalExpired {
            program: Program::Git,
            minutes: 1
        },
        "secret_approval_expired",
        "No answer to the git request within 1 minute; nothing was sent."
    );
    golden!(
        secret_approval_expired,
        Refusal::SecretApprovalExpired {
            program: Program::Ssh,
            minutes: 7
        },
        "secret_approval_expired",
        "No answer to the ssh request within 7 minutes; nothing was sent."
    );
    golden!(
        secret_approval_unavailable,
        Refusal::SecretApprovalUnavailable,
        "secret_approval_unavailable",
        "The approval service is not reachable, so nothing was sent; try again later."
    );
    golden!(
        secret_not_delivered,
        Refusal::SecretNotDelivered,
        "secret_not_delivered",
        "The typed secret could not be read, so nothing was sent; run the command again."
    );
    golden!(
        secret_not_maskable,
        Refusal::SecretNotMaskable,
        "secret_not_maskable",
        "AFT could not hide this secret in the command's output, so nothing was sent."
    );
    golden!(
        secret_card_lost,
        Refusal::SecretCardLost,
        "secret_card_lost",
        "The approval card closed before an answer (AFT stopped or lost its connection); run the command again."
    );
    golden!(
        secret_caller_unverified,
        Refusal::SecretCallerUnverified {
            program: Program::Git
        },
        "secret_caller_unverified",
        "git asked for a secret from outside this command's process session, so nothing was sent."
    );
    #[cfg(target_os = "macos")]
    golden!(
        git_installation_untrusted_macos,
        Refusal::GitInstallationUntrusted { path: "/my/bin/git" },
        "git_installation_untrusted",
        "AFT doesn't give a sign-in to this Git (/my/bin/git). Use the Git from Apple, Homebrew or Xcode."
    );
    #[cfg(target_os = "linux")]
    golden!(
        git_installation_untrusted_linux,
        Refusal::GitInstallationUntrusted { path: "/my/bin/git" },
        "git_installation_untrusted",
        "AFT doesn't give a sign-in to this Git (/my/bin/git). Use the Git that your system installed."
    );
    golden!(
        git_source_unavailable,
        Refusal::GitSourceUnavailable,
        "git_source_unavailable",
        "AFT found no Git that it may run itself to fetch your login. Install Apple's Command Line Tools with \"xcode-select --install\", then run the command again."
    );
    golden!(
        secret_program_not_served,
        Refusal::SecretProgramNotServed {
            program: Program::Ssh
        },
        "secret_caller_unverified",
        "ssh asked for a secret from outside this command's process session, so nothing was sent."
    );
    golden!(
        secret_command_too_long,
        Refusal::SecretCommandTooLong,
        "secret_command_too_long",
        "The command is too long to show on an approval card (over 2,048 bytes); the command did not run."
    );
    golden!(
        secret_request_invalid_working_folder,
        Refusal::SecretRequestInvalid { reason: SecretRequestInvalidReason::WorkingFolderTooLong },
        "secret_request_invalid",
        "AFT could not build a valid approval request (the working folder path is over 1,024 bytes); nothing was sent."
    );
    golden!(
        ssh_too_old,
        Refusal::SshTooOld,
        "ssh_too_old",
        "This ssh is older than OpenSSH 8.9 and can't report the server it logs in to, so AFT sent no signature."
    );
    golden!(
        ssh_forwarded_refused,
        Refusal::SshForwardedRefused,
        "ssh_forwarded_refused",
        "A signature request came through a forwarded agent connection, so AFT refused it."
    );
    golden!(
        ssh_agent_request_refused,
        Refusal::SshAgentRequestRefused,
        "ssh_agent_request_refused",
        "The command asked AFT's ssh agent to add, remove or lock keys; it only lists keys and signs logins."
    );
    golden!(
        ssh_host_unknown,
        Refusal::SshHostUnknown { host: Some("deploy.example") },
        "ssh_host_unknown",
        "ssh is logging in to a server this computer does not know (deploy.example), so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too."
    );
    golden!(
        ssh_host_unknown_without_a_name,
        Refusal::SshHostUnknown { host: None },
        "ssh_host_unknown",
        "ssh is logging in to a server this computer does not know, so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too."
    );
    golden!(
        sudo_not_available_remote,
        Refusal::SudoNotAvailableHere {
            reason: SudoUnavailableReason::RemoteRun
        },
        "sudo_not_available_here",
        "sudo with an approved password is not available for remote runs; the command did not run."
    );
    golden!(
        sudo_unsupported_os,
        Refusal::SudoUnsupportedOs,
        "sudo_unsupported_os",
        "sudo with an approved password is not supported on Windows; the command did not run."
    );
    golden!(
        sudo_fields_unexpected,
        Refusal::SudoFieldsUnexpected,
        "sudo_fields_unexpected",
        "The `sudo` parameter is only for commands that run sudo; the command did not run."
    );
    golden!(
        sudo_shape_longer_command,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::LongerCommand },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it is part of a longer command); the command did not run."
    );
    golden!(
        sudo_fields_missing,
        Refusal::SudoFieldsMissing,
        "sudo_fields_missing",
        "A sudo command needs the `sudo` parameter (purpose, expects, undoable); the command did not run."
    );
    golden!(
        secret_vault_feature_off,
        Refusal::SecretVaultFeatureOff { program: Program::Ssh },
        "secret_vault_feature_off",
        "The credential vault has local secrets for ssh turned off, so nothing was sent; the user can turn it on with `ck auth secret local-programs`."
    );
    golden!(
        sudo_binary_untrusted,
        Refusal::SudoBinaryUntrusted { path: "/usr/bin/sudo" },
        "sudo_binary_untrusted",
        "This computer's sudo at /usr/bin/sudo is not the system's root-owned sudo, so AFT gave it no password; the command did not run."
    );
    golden!(
        sudo_password_rejected,
        Refusal::SudoPasswordRejected,
        "sudo_password_rejected",
        "sudo did not accept the password, and AFT does not try again; the command did not run."
    );
    golden!(
        sudo_root_left_running,
        Refusal::SudoRootLeftRunning {
            pids: &[4127, 4123]
        },
        "sudo_root_left_running",
        "Root processes started by this sudo command are still running: 4123, 4127."
    );
    golden!(
        secret_env_reserved,
        Refusal::SecretEnvReserved { name: "SUDO_ASKPASS" },
        "secret_env_reserved",
        "SUDO_ASKPASS is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."
    );

    golden!(
        sudo_shape_variables_or_substitutions,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::VariablesOrSubstitutions },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (its arguments use variables or substitutions); the command did not run."
    );
    golden!(
        sudo_shape_preceding_assignment,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::PrecedingAssignment },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it is preceded by a variable assignment); the command did not run."
    );
    golden!(
        sudo_shape_preserve_environment,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::PreserveEnvironment },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it uses -E or --preserve-env); the command did not run."
    );
    golden!(
        sudo_shape_environment_argument,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::EnvironmentArgument },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it passes VAR=value); the command did not run."
    );
    golden!(
        sudo_shape_timeout_watch_or_script,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::TimeoutWatchOrScript },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it runs inside timeout, watch or script); the command did not run."
    );
    golden!(
        sudo_shape_no_command,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::NoCommand },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it names no command); the command did not run."
    );
    golden!(
        sudo_shape_unsupported_option,
        Refusal::SudoShapeRefused { reason: SudoShapeReason::UnsupportedOption },
        "sudo_shape_refused",
        "sudo must be the whole command: one plain sudo word with literal arguments (it uses an option other than -u <account>); the command did not run."
    );
    golden!(
        sudo_not_available_interactive,
        Refusal::SudoNotAvailableHere { reason: SudoUnavailableReason::InteractiveTerminal },
        "sudo_not_available_here",
        "sudo with an approved password is not available for interactive terminals; the command did not run."
    );
    golden!(
        sudo_not_available_background,
        Refusal::SudoNotAvailableHere { reason: SudoUnavailableReason::BackgroundCommand },
        "sudo_not_available_here",
        "sudo with an approved password is not available for background commands; the command did not run."
    );
    golden!(
        sudo_not_available_placeholders,
        Refusal::SudoNotAvailableHere { reason: SudoUnavailableReason::SecretPlaceholders },
        "sudo_not_available_here",
        "sudo with an approved password is not available for commands with secret placeholders; the command did not run."
    );
    golden!(
        sudo_not_available_without_agent_scope,
        Refusal::SudoNotAvailableHere { reason: SudoUnavailableReason::NoVerifiedAgentScope },
        "sudo_not_available_here",
        "sudo with an approved password is not available for sessions AFT can't tie to an agent; the command did not run."
    );
    golden!(
        secret_request_invalid_sudo_text_length,
        Refusal::SecretRequestInvalid { reason: SecretRequestInvalidReason::SudoTextTooLong },
        "secret_request_invalid",
        "AFT could not build a valid approval request (the sudo purpose or expects text is over 512 bytes); nothing was sent."
    );
    golden!(
        secret_request_invalid_sudo_text_controls,
        Refusal::SecretRequestInvalid { reason: SecretRequestInvalidReason::SudoTextControlCharacters },
        "secret_request_invalid",
        "AFT could not build a valid approval request (the sudo purpose or expects text holds control characters); nothing was sent."
    );
    golden!(
        secret_request_invalid_vault_format,
        Refusal::SecretRequestInvalid { reason: SecretRequestInvalidReason::VaultFormatRefused },
        "secret_request_invalid",
        "AFT could not build a valid approval request (the vault refused the request's format); nothing was sent."
    );

    golden!(
        git_declined,
        Refusal::SecretDeclined {
            program: Program::Git
        },
        "secret_not_approved",
        "The user declined the git request; nothing was sent."
    );
    golden!(
        git_expired,
        Refusal::SecretApprovalExpired {
            program: Program::Git,
            minutes: 12
        },
        "secret_approval_expired",
        "No answer to the git request within 12 minutes; nothing was sent."
    );
    golden!(
        secret_env_reserved_numbered,
        Refusal::SecretEnvReserved { name: "GIT_CONFIG_KEY_3" },
        "secret_env_reserved",
        "GIT_CONFIG_KEY_3 is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."
    );
    golden!(
        secret_env_reserved_control,
        Refusal::SecretEnvReserved { name: "GIT_CONFIG_KEY_\u{1b}" },
        "secret_env_reserved",
        "$'GIT_CONFIG_KEY_\\x1b' is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."
    );
    golden!(
        secret_env_reserved_format_character,
        Refusal::SecretEnvReserved { name: "GIT_CONFIG_KEY_\u{202e}" },
        "secret_env_reserved",
        "$'GIT_CONFIG_KEY_\\u202e' is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."
    );

    golden!(
        secret_env_reserved_line_separator,
        Refusal::SecretEnvReserved { name: "GIT_CONFIG_KEY_\u{2028}" },
        "secret_env_reserved",
        "$'GIT_CONFIG_KEY_\\u2028' is set by AFT for approved secrets and cannot be passed in `env`; the command did not run."
    );

    fn lines(reason: NothingGiven, programs: &[Program]) -> Vec<String> {
        programs
            .iter()
            .map(|program| Refusal::nothing(*program, reason).render())
            .collect()
    }

    #[test]
    fn each_end_of_an_approval_has_the_approved_sentence() {
        use NothingGiven::*;
        for (reason, sentence) in [
            (CardWithdrawn, "The approval card was withdrawn, so nothing was sent."),
            (AskerEnded, "The Fonso or worker that asked has ended, so nothing was sent."),
            (CardUnreadable, "The approval service could not show AFT the card's answer, so nothing was sent; run the command again."),
            (AnswerInvalid, "AFT could not understand the card's answer, so nothing was sent; run the command again."),
            (AnswerNotDeleted, "The approval service did not confirm that it deleted the answer, so nothing was sent; run the command again."),
            (VaultSilent, "The vault did not answer after the approval, so nothing was sent; try again later."),
            (VaultRefused, "The vault did not give the approved secret, so nothing was sent."),
            (ApprovalNotSaved, "AFT could not save the approval, so nothing was sent; run the command again."),
        ] {
            assert_eq!(
                lines(reason, &[Program::Ssh, Program::Git, Program::Sudo]),
                [
                    sentence.to_owned(),
                    sentence.to_owned(),
                    sentence.replace("so nothing was sent", "so the command did not run"),
                ]
            );
        }
        for (reason, program, sentence) in [
            (KeyFileLocked, Program::Ssh, "The key file could not be unlocked, so nothing was sent; the passphrase may be wrong."),
            (AgentGaveNothing, Program::Ssh, "The user's ssh agent gave no signature, so nothing was sent."),
            (HelperHasNoLogin, Program::Git, "Git's credential helper has no login for this site, so nothing was sent."),
            (ServerUnreachable, Program::Git, "The server could not be reached after the approval, so nothing was sent; run the command again."),
            (HandoffFailed, Program::Ssh, "AFT could not hand the secret to ssh, so nothing was sent; run the command again."),
            (HandoffFailed, Program::Git, "AFT could not hand the secret to git, so nothing was sent; run the command again."),
            (HandoffFailed, Program::Sudo, "AFT could not hand the secret to sudo, so the command did not run; run the command again."),
            (SudoNotStarted, Program::Sudo, "sudo did not start, so the command did not run; run the command again."),
            (SudoUnverified, Program::Sudo, "sudo did not pass AFT's process check, so it got no password; the command did not run."),
        ] {
            assert_eq!(lines(reason, &[program]), [sentence]);
        }
    }

    #[test]
    fn a_refusal_that_names_no_program_says_for_sudo_that_the_command_did_not_run() {
        for (refusal, line) in [
            (Refusal::SecretApprovalUnavailable, "The approval service is not reachable, so the command did not run; try again later."),
            (Refusal::SecretNotDelivered, "The typed secret could not be read, so the command did not run; run the command again."),
            (Refusal::SecretNotMaskable, "AFT could not hide this secret in the command's output, so the command did not run."),
        ] {
            assert_eq!(refusal.render_for(Program::Sudo), line);
            assert_eq!(SudoRefusal::from_refusal(refusal).render(), line);
            assert!(refusal.render().contains("nothing was sent"));
        }
    }

    #[test]
    fn a_stored_sudo_reason_survives_and_older_records_blame_nobody() {
        let refusal = Refusal::nothing(Program::Sudo, NothingGiven::VaultSilent);
        let stored = serde_json::to_value(SudoRefusal::from_refusal(refusal)).unwrap();
        // The code stays one that older versions know.
        assert_eq!(
            stored,
            serde_json::json!({"code":"secret_not_delivered", "reason":"vault_silent"})
        );
        let read = |value| serde_json::from_value::<SudoRefusal>(value).unwrap();
        assert_eq!(read(stored).refusal(), refusal);
        for (stored, line) in [
            (serde_json::json!({"code":"secret_not_approved"}), "The vault did not give the approved secret, so the command did not run."),
            (serde_json::json!({"code":"secret_not_approved", "declined":true}), "The user declined the sudo request; the command did not run."),
            (serde_json::json!({"code":"secret_approval_unavailable", "unreachable":true}), "The approval service is not reachable, so the command did not run; try again later."),
            (serde_json::json!({"code":"secret_not_delivered"}), "The typed secret could not be read, so the command did not run; run the command again."),
        ] {
            assert_eq!(read(stored).render(), line);
        }
    }

    #[test]
    fn a_long_card_counts_its_hours_and_a_stored_sudo_result_keeps_them() {
        for (minutes, time) in [
            (1, "1 minute"),
            (10, "10 minutes"),
            (59, "59 minutes"),
            (60, "1 hour"),
            (1_439, "24 hours"),
            (1_440, "24 hours"),
        ] {
            let refusal = Refusal::SecretApprovalExpired {
                program: Program::Sudo,
                minutes,
            };
            let text =
                format!("No answer to the sudo request within {time}; the command did not run.");
            assert_eq!(refusal.render(), text);
            let stored = serde_json::to_string(&SudoRefusal::from_refusal(refusal)).unwrap();
            assert_eq!(stored.contains("minutes"), minutes != 10, "{stored}");
            let read: SudoRefusal = serde_json::from_str(&stored).unwrap();
            assert_eq!(read.render(), text);
        }
    }

    golden!(
        too_many_open_ssh,
        Refusal::nothing(Program::Ssh, NothingGiven::TooManyOpen),
        "secret_too_many_open",
        "Too many questions about saved keys and logins are still open, so nothing was sent. Ask the person to answer or decline them, then try again."
    );
    golden!(
        wait_interrupted_sudo,
        Refusal::nothing(Program::Sudo, NothingGiven::WaitInterrupted),
        "secret_wait_interrupted",
        "AFT stopped or lost its connection before an answer, so the command did not run. The approval card stays open; run the command again."
    );

    #[test]
    fn program_names_are_closed() {
        assert_eq!(Program::Sudo.as_str(), "sudo");
        assert_eq!(Program::Ssh.as_str(), "ssh");
        assert_eq!(Program::Git.as_str(), "git");
    }

    #[test]
    fn shape_reason_order_is_closed_and_pinned() {
        assert_eq!(
            SudoShapeReason::ALL.map(SudoShapeReason::as_str),
            [
                "it is part of a longer command",
                "its arguments use variables or substitutions",
                "it is preceded by a variable assignment",
                "it uses -E or --preserve-env",
                "it passes VAR=value",
                "it runs inside timeout, watch or script",
                "it names no command",
                "it uses an option other than -u <account>",
            ]
        );
        for pair in SudoShapeReason::ALL.windows(2) {
            assert_eq!(
                SudoShapeReason::first_applicable([pair[1], pair[0]]),
                Some(pair[0])
            );
        }
        assert_eq!(SudoShapeReason::first_applicable([]), None);
    }

    #[test]
    fn sudo_e_without_command_renders_earlier_applicable_reason() {
        // `sudo -E` both preserves the environment and names no root command.
        let reason = SudoShapeReason::first_applicable([
            SudoShapeReason::NoCommand,
            SudoShapeReason::PreserveEnvironment,
        ])
        .unwrap();
        assert_eq!(
            Refusal::SudoShapeRefused { reason }.render().as_bytes(),
            b"sudo must be the whole command: one plain sudo word with literal arguments (it uses -E or --preserve-env); the command did not run."
        );
    }

    #[test]
    fn pids_are_numeric_ascending_and_input_is_unchanged() {
        let pids = [100, 2, 11];
        assert_eq!(
            Refusal::SudoRootLeftRunning { pids: &pids }.render(),
            "Root processes started by this sudo command are still running: 2, 11, 100."
        );
        assert_eq!(pids, [100, 2, 11]);
    }

    #[test]
    fn substituted_metadata_is_not_another_template() {
        assert_eq!(
            Refusal::SshHostUnknown {
                host: Some("{program}")
            }
            .render(),
            "ssh is logging in to a server this computer does not know ({program}), so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too."
        );
        assert_eq!(
            Refusal::SudoBinaryUntrusted { path: "/{path}/sudo" }.render(),
            "This computer's sudo at /{path}/sudo is not the system's root-owned sudo, so AFT gave it no password; the command did not run."
        );
    }

    #[test]
    fn multiple_operations_deduplicate_lines_not_codes_in_first_occurrence_order() {
        let mut notices = RefusalLines::new();
        notices.push(Refusal::SshHostUnknown {
            host: Some("first.example"),
        });
        notices.push(Refusal::SecretDeclined {
            program: Program::Ssh,
        });
        notices.push(Refusal::SshHostUnknown {
            host: Some("first.example"),
        });
        notices.push(Refusal::SshHostUnknown {
            host: Some("second.example"),
        });
        notices.push(Refusal::SecretDeclined {
            program: Program::Ssh,
        });
        let expected = [
            "ssh is logging in to a server this computer does not know (first.example), so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too.",
            "The user declined the ssh request; nothing was sent.",
            "ssh is logging in to a server this computer does not know (second.example), so AFT sent no signature. Ask the person to log in to it once in a terminal; after that it works here too.",
        ];
        assert_eq!(notices.lines(), expected);
        assert_eq!(notices.into_lines(), expected);
    }

    #[test]
    fn equivalent_pid_lists_deduplicate_after_rendering() {
        let mut notices = RefusalLines::default();
        notices.push(Refusal::SudoRootLeftRunning {
            pids: &[4127, 4123],
        });
        notices.push(Refusal::SudoRootLeftRunning {
            pids: &[4123, 4127],
        });
        assert_eq!(
            notices.lines(),
            ["Root processes started by this sudo command are still running: 4123, 4127."]
        );
    }

    #[test]
    fn no_refusal_means_no_notice() {
        assert!(RefusalLines::new().into_lines().is_empty());
    }

    #[test]
    fn escaped_env_names_keep_quotes_backslashes_and_unicode_unambiguous() {
        assert_eq!(escape_env_name("a'\\\n"), "$'a\\'\\\\\\x0a'");
        assert_eq!(
            escape_env_name("\u{85}\u{ad}\u{13430}\u{e0001}"),
            "$'\\u0085\\u00ad\\U00013430\\U000e0001'"
        );
        assert_eq!(escape_env_name("\r\n\0"), "$'\\x0d\\x0a\\x00'");
        assert_eq!(escape_env_name("SSH_AUTH_SOCK"), "SSH_AUTH_SOCK");
    }
}
