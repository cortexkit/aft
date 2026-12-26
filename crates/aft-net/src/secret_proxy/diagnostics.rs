use super::State;
use bytes::Bytes;
use zeroize::Zeroizing;

/// Only fixed codes cross the diagnostic boundary, never transport errors or
/// request data that could contain credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    RequestLimit,
    Stopped,
    GenerationInvalid,
    HostMismatch,
    InvalidRequest,
    UnscannedLabel,
    BodyInvalid,
    UpstreamConnectTimeout,
    UpstreamConnect,
    UpstreamTls,
    UpstreamHttp,
    VaultUnavailable,
    TooManyOpen,
    LocationMismatch,
    MaterialInvalid,
    MaterialTooShort,
    MaterialInstall,
    AuditFailed,
    UpstreamSend,
    ResponseInvalid,
    ScrubFailed,
    ConnectMethod,
    ConnectCaller,
    ConnectProtocol,
    ConnectionLimit,
    ProxyAuthMissing,
    ProxyAuth,
    ConnectAuthority,
    TlsConfiguration,
    ApprovalExpired,
    ApprovalDeclined,
    ApprovalWithdrawn,
    ApprovalNotGranted,
    ApprovalPendingAtDeadline,
    KeyNotFilled(Option<crate::secret::NotFoundReason>),
    PortNotAllowed,
    HttpsOnly,
}

impl Reason {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::RequestLimit => "request_limit",
            Self::Stopped => "stopped",
            Self::GenerationInvalid => "generation_invalid",
            Self::HostMismatch => "host_mismatch",
            Self::InvalidRequest => "invalid_request",
            Self::UnscannedLabel => "unscanned_label",
            Self::BodyInvalid => "body_invalid",
            Self::UpstreamConnectTimeout => "upstream_connect_timeout",
            Self::UpstreamConnect => "upstream_connect",
            Self::UpstreamTls => "upstream_tls",
            Self::UpstreamHttp => "upstream_http",
            Self::VaultUnavailable => "vault_unavailable",
            Self::TooManyOpen => "too_many_open",
            Self::LocationMismatch => "location_mismatch",
            Self::MaterialInvalid => "material_invalid",
            Self::MaterialTooShort => "material_too_short",
            Self::MaterialInstall => "material_install",
            Self::AuditFailed => "audit_failed",
            Self::UpstreamSend => "upstream_send",
            Self::ResponseInvalid => "response_invalid",
            Self::ScrubFailed => "scrub_failed",
            Self::ConnectMethod => "connect_method",
            Self::ConnectCaller => "connect_caller_unverified",
            Self::ConnectProtocol => "connect_protocol",
            Self::ConnectionLimit => "connection_limit",
            Self::ProxyAuthMissing => "proxy_auth_missing",
            Self::ProxyAuth => "proxy_auth",
            Self::ConnectAuthority => "connect_authority",
            Self::TlsConfiguration => "tls_configuration",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalDeclined => "approval_declined",
            Self::ApprovalWithdrawn => "approval_withdrawn",
            Self::ApprovalNotGranted => "approval_not_granted",
            Self::ApprovalPendingAtDeadline => "approval_pending_at_deadline",
            Self::KeyNotFilled(_) => "key_not_filled",
            Self::PortNotAllowed => "port_not_allowed",
            Self::HttpsOnly => "https_only",
        }
    }
}

pub(super) fn refusal_line(reason: Reason, label: &str, host: &str) -> String {
    let sentence;
    let explanation = match reason {
        Reason::RequestLimit | Reason::ConnectionLimit => "Too many requests at once. Try again shortly.",
        Reason::Stopped => "The proxy for this command has stopped.",
        Reason::GenerationInvalid => "AFT restarted the proxy. Run the command again.",
        Reason::HostMismatch => "This secret is not saved for this host.",
        Reason::InvalidRequest => "The request could not be read.",
        Reason::UnscannedLabel => "This secret was not named in the command when it started.",
        Reason::BodyInvalid => {
            "The body is not valid JSON or is larger than 1 MiB, so it could not be checked for a placeholder."
        }
        Reason::UpstreamConnectTimeout => "The host did not answer in time.",
        Reason::UpstreamConnect => "AFT could not connect to the host.",
        Reason::UpstreamTls => "The host's certificate was not accepted.",
        Reason::UpstreamHttp | Reason::UpstreamSend => "The request could not be sent to the host.",
        Reason::ResponseInvalid => "The host's reply could not be checked for the secret.",
        Reason::VaultUnavailable => "The vault did not release the secret.",
        Reason::TooManyOpen => {
            sentence = sentence_start(super::unfilled::TOO_MANY_OPEN);
            &sentence
        }
        Reason::LocationMismatch => "The placeholder is not in a place where this secret may go.",
        Reason::MaterialInvalid => "The saved secret cannot be used in this place.",
        Reason::MaterialTooShort => {
            sentence = format!(
                "The saved key `{label}` is shorter than {} characters. AFT can't hide so short a key in a command's output, so it doesn't use it.",
                secret_rules::material::MIN_KEY_LEN
            );
            &sentence
        }
        Reason::MaterialInstall | Reason::AuditFailed | Reason::ScrubFailed | Reason::TlsConfiguration => {
            "AFT's proxy had an internal error. Nothing was sent."
        }
        Reason::ConnectMethod | Reason::ProxyAuth | Reason::ConnectAuthority
        | Reason::ConnectCaller | Reason::ConnectProtocol | Reason::ProxyAuthMissing => {
            "The command's proxy request is not supported."
        }
        Reason::ApprovalExpired => "The approval request expired.",
        Reason::ApprovalDeclined => "The approval was declined.",
        Reason::ApprovalWithdrawn => "The approval request was withdrawn.",
        Reason::ApprovalNotGranted => "The approval was not granted.",
        Reason::ApprovalPendingAtDeadline => "The approval hasn't been answered yet.",
        Reason::KeyNotFilled(reason) => {
            sentence = sentence_start(super::unfilled::no_key_sentence(reason));
            &sentence
        }
        Reason::PortNotAllowed => {
            sentence = sentence_start(super::unfilled::PORT_NOT_ALLOWED);
            &sentence
        }
        Reason::HttpsOnly => super::unfilled::HTTPS_ONLY,
    };
    format!("AFT's secret proxy refused the request: {label} ({host}). {explanation}")
}

fn sentence_start(text: &str) -> String {
    let (first, rest) = text.split_at(text.chars().next().map_or(0, char::len_utf8));
    first.to_uppercase() + rest
}

pub(super) fn scrubbed_refusal_body(
    state: &State,
    reason: Reason,
    label: &str,
    host: &str,
) -> Result<Bytes, ()> {
    let line = Zeroizing::new(refusal_line(reason, label, host));
    state.scrub(line.as_bytes()).map(Bytes::from)
}

#[derive(Clone)]
pub(super) struct Refusal {
    pub(super) reason: Reason,
    pub(super) label: String,
    pub(super) approval: Option<crate::secret::requests::ApprovalMetadata>,
    pub(super) outcome: Option<&'static str>,
    /// Why the vault released nothing: its own error code or a fixed word.
    pub(super) vault_code: Option<String>,
    /// Every key of the request that wasn't filled in, when that is the reason.
    pub(super) unfilled: Vec<(String, super::unfilled::Cause)>,
}

impl Refusal {
    /// The vault released nothing for `label`, for the reason `code` names.
    pub(super) fn vault_unavailable(label: &str, code: &str) -> Self {
        Self {
            vault_code: Some(code.to_owned()),
            ..Self::for_label(Reason::VaultUnavailable, label)
        }
    }

    pub(super) fn new(reason: Reason) -> Self {
        Self::for_label(reason, "")
    }

    pub(super) fn for_label(reason: Reason, label: &str) -> Self {
        Self {
            reason,
            label: label.to_owned(),
            approval: None,
            outcome: None,
            vault_code: None,
            unfilled: Vec::new(),
        }
    }
}

pub(super) fn log_refusal(state: &State, reason: Reason, label: &str, host: &str) {
    log_approval_refusal(state, reason, label, host, None, None, None);
}

pub(super) fn log_approval_refusal(
    state: &State,
    reason: Reason,
    label: &str,
    host: &str,
    approval: Option<&crate::secret::requests::ApprovalMetadata>,
    outcome: Option<&str>,
    vault_code: Option<&str>,
) {
    // Even a syntactically valid label or host can spell an installed key.
    // Scrub permitted metadata fields and quote them to keep one line.
    let safe = |value: &str| state.safe_text(value);
    let mut line = format!(
        "secret proxy refused reason={} label={:?} host={:?}",
        reason.code(),
        safe(label),
        safe(host),
    );
    if let Some(code) = vault_code {
        // A code has a fixed alphabet, but that alphabet can spell a key too.
        line.push_str(&format!(" code={}", safe(code)));
    }
    if let Some(outcome) = outcome {
        let request_id = match approval {
            Some(approval) => approval.request_id.as_deref(),
            None => Some(""),
        };
        if let Some(request_id) = request_id {
            line.push_str(&format!(" request_id={:?}", safe(request_id)));
        }
        if approval.is_some_and(|approval| approval.filed_by_vault) {
            line.push_str(" filed_by=vault");
        }
        line.push_str(&format!(" outcome={outcome} "));
        if reason == Reason::ApprovalNotGranted {
            let code = approval.and_then(|a| a.outcome_code).unwrap_or("unlisted");
            line.push_str(&format!("code={code}"));
        } else {
            line.pop();
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    state.test_refusals.lock().push(line.clone());
    aft_base::slog_warn!("{line}");
}
