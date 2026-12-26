//! Approved notices for local secret delivery. No renderer accepts secret material.

use regex::Regex;
use std::sync::OnceLock;

// Shown instead of output AFT can't mask safely. Keep its text in one place.
pub const OUTPUT_WITHHELD_NOTICE: &str =
    "Output withheld: it could contain an approved secret that AFT can't mask safely here.";
pub(crate) const COMPUTER_REMOVED: &str = "This computer isn't in the person's CortexKit account any more, so saved keys given for all their computers can't be used here.";

/// The program whose approval or caller check was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Program {
    Sudo,
    Ssh,
    Git,
}

impl Program {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Ssh => "ssh",
            Self::Git => "git",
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

/// Only non-secret metadata belongs in a refusal, never a password, key or token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal<'a> {
    SecretNotApproved {
        program: Program,
    },
    SudoDeclined,
    SecretApprovalExpired {
        program: Program,
        minutes: u64,
    },
    SudoAnswerTimedOut {
        minutes: u64,
    },
    SecretApprovalUnavailable,
    SecretApprovalUnreachable {
        program: Program,
    },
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
    },
    #[serde(rename = "secret_approval_unavailable")]
    ApprovalUnavailable {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unreachable: bool,
    },
    #[serde(rename = "not_found")]
    ComputerRemoved,
    #[serde(rename = "secret_card_lost")]
    CardLost,
    #[serde(rename = "secret_not_maskable")]
    NotMaskable,
    #[serde(rename = "secret_not_delivered")]
    NotDelivered,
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
        append_ending_line(output, &self.refusal().render(), trailer);
    }
    pub fn from_refusal(refusal: Refusal<'_>) -> Self {
        match refusal {
            Refusal::SudoPasswordRejected => Self::PasswordRejected,
            Refusal::SudoRequiresTerminal => Self::RequiresTerminal,
            Refusal::SudoNonPasswordPrompt => Self::NonPasswordPrompt,
            Refusal::SecretNotApproved { .. } => Self::NotApproved { declined: false },
            Refusal::SudoDeclined => Self::NotApproved { declined: true },
            Refusal::SecretApprovalExpired { .. } => Self::ApprovalExpired { no_answer: false },
            Refusal::SudoAnswerTimedOut { .. } => Self::ApprovalExpired { no_answer: true },
            Refusal::SecretApprovalUnavailable => Self::ApprovalUnavailable { unreachable: false },
            Refusal::SecretApprovalUnreachable { .. } => {
                Self::ApprovalUnavailable { unreachable: true }
            }
            Refusal::SecretComputerRemoved => Self::ComputerRemoved,
            Refusal::SecretCardLost => Self::CardLost,
            Refusal::SecretNotMaskable => Self::NotMaskable,
            Refusal::SecretVaultFeatureOff { .. } => Self::VaultFeatureOff,
            Refusal::SecretCommandTooLong => Self::CommandTooLong,
            Refusal::SecretRequestInvalid { reason } => Self::RequestInvalid { reason },
            _ => Self::NotDelivered,
        }
    }
    pub fn refusal(&self) -> Refusal<'_> {
        match self {
            Self::PasswordRejected => Refusal::SudoPasswordRejected,
            Self::RequiresTerminal => Refusal::SudoRequiresTerminal,
            Self::NonPasswordPrompt => Refusal::SudoNonPasswordPrompt,
            Self::NotApproved { declined: false } => Refusal::SecretNotApproved {
                program: Program::Sudo,
            },
            Self::NotApproved { declined: true } => Refusal::SudoDeclined,
            Self::ApprovalExpired { no_answer: false } => Refusal::SecretApprovalExpired {
                program: Program::Sudo,
                minutes: 10,
            },
            Self::ApprovalExpired { no_answer: true } => {
                Refusal::SudoAnswerTimedOut { minutes: 10 }
            }
            Self::ApprovalUnavailable { unreachable: false } => Refusal::SecretApprovalUnavailable,
            Self::ApprovalUnavailable { unreachable: true } => Refusal::SecretApprovalUnreachable {
                program: Program::Sudo,
            },
            Self::ComputerRemoved => Refusal::SecretComputerRemoved,
            Self::CardLost => Refusal::SecretCardLost,
            Self::NotMaskable => Refusal::SecretNotMaskable,
            Self::NotDelivered => Refusal::SecretNotDelivered,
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
    /// The single code-to-text table for every local-secret refusal.
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::SecretNotApproved { .. } => ("secret_not_approved", "The user declined the {program} request; nothing was sent."),
            Self::SudoDeclined => ("secret_not_approved", "The user declined the sudo request; the command did not run."),
            Self::SudoAnswerTimedOut { .. } => ("secret_approval_expired", "No answer to the sudo request within {minutes} minutes; the command did not run."),
            Self::SecretApprovalExpired { .. } => ("secret_approval_expired", "No answer to the {program} request within {minutes} minutes; nothing was sent."),
            Self::SecretApprovalUnreachable { program: Program::Sudo } => ("secret_approval_unavailable", "The approval service is not reachable, so the command did not run; try again later."),
            Self::SecretApprovalUnavailable | Self::SecretApprovalUnreachable { .. } => ("secret_approval_unavailable", "The approval service is not reachable, so nothing was sent; try again later."),
            Self::SecretComputerRemoved => ("not_found", COMPUTER_REMOVED),
            Self::SecretVaultFeatureOff { .. } => ("secret_vault_feature_off", "The credential vault has local secrets for {program} turned off, so nothing was sent; the user can turn it on with `ck auth secret local-programs`."),
            Self::SecretNotDelivered => ("secret_not_delivered", "The typed secret could not be read, so nothing was sent; run the command again."),
            Self::SecretNotMaskable => ("secret_not_maskable", "AFT could not hide this secret in the command's output, so nothing was sent."),
            Self::SecretCardLost => ("secret_card_lost", "The approval card closed before an answer (AFT stopped or lost its connection); run the command again."),
            Self::SecretCallerUnverified { .. } => ("secret_caller_unverified", "{program} asked for a secret from outside this command's process session, so nothing was sent."),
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
    pub fn render(&self) -> String {
        let template = self.entry().1;
        match self {
            Self::SecretNotApproved { program }
            | Self::SecretCallerUnverified { program }
            | Self::SecretProgramNotServed { program }
            | Self::SecretVaultFeatureOff { program } => {
                template.replace("{program}", program.as_str())
            }
            Self::SecretApprovalExpired { program, minutes } => template
                .replace("{program}", program.as_str())
                .replace("{minutes}", &minutes.to_string()),
            Self::SudoAnswerTimedOut { minutes } => {
                template.replace("{minutes}", &minutes.to_string())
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
            Self::SudoDeclined
            | Self::SecretApprovalUnavailable
            | Self::SecretApprovalUnreachable { .. }
            | Self::SecretComputerRemoved
            | Self::SecretNotDelivered
            | Self::SecretNotMaskable
            | Self::SecretCardLost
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
        secret_not_approved,
        Refusal::SecretNotApproved {
            program: Program::Sudo
        },
        "secret_not_approved",
        "The user declined the sudo request; nothing was sent."
    );
    golden!(
        sudo_declined,
        Refusal::SudoDeclined,
        "secret_not_approved",
        "The user declined the sudo request; the command did not run."
    );
    golden!(
        sudo_expired,
        Refusal::SudoAnswerTimedOut { minutes: 9 },
        "secret_approval_expired",
        "No answer to the sudo request within 9 minutes; the command did not run."
    );
    golden!(
        sudo_service_unreachable,
        Refusal::SecretApprovalUnreachable {
            program: Program::Sudo
        },
        "secret_approval_unavailable",
        "The approval service is not reachable, so the command did not run; try again later."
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
        Refusal::SecretNotApproved {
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
        notices.push(Refusal::SecretNotApproved {
            program: Program::Ssh,
        });
        notices.push(Refusal::SshHostUnknown {
            host: Some("first.example"),
        });
        notices.push(Refusal::SshHostUnknown {
            host: Some("second.example"),
        });
        notices.push(Refusal::SecretNotApproved {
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
