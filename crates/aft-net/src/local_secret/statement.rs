//! Codec for local-program approvals and named or name-less proxy secret selection.
//! Sudo and SSH follow the vault owner's tagged secret-local-use-vectors-v1.2 samples.
//! HTTPS proxy requests and Basic locations follow secret-basic-auth-vectors-v1.

use std::sync::OnceLock;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_protocol::scope::ScopeStamp;

use super::refusal::{Refusal, SecretRequestInvalidReason};
use crate::secret::vault::Material;
use crate::secret::vault_card::VaultFault;
use crate::secret::wire::{ApprovalRequest, FiledCard, ReleasedApiKey};

pub const MAX_COMMAND_BYTES: usize = 2048;
pub const MAX_WORKDIR_BYTES: usize = 1024;
pub const MAX_SUDO_TEXT_BYTES: usize = 512;

fn invalid() -> Refusal<'static> {
    Refusal::SecretRequestInvalid {
        reason: SecretRequestInvalidReason::VaultFormatRefused,
    }
}

/// Control (Cc) and format (Cf) characters, plus the line and paragraph
/// separators (Zl, Zp): approval cards draw U+2028 and U+2029 as line breaks,
/// so one inside a field could fake a fact line on the card.
fn has_controls(text: &str) -> bool {
    static CONTROLS: OnceLock<regex::Regex> = OnceLock::new();
    CONTROLS
        .get_or_init(|| {
            regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("Unicode categories")
        })
        .is_match(text)
}

/// Display fields may not introduce lines, invisible formatting or unbounded text.
/// Command arguments instead use `quote_argv` to show those characters visibly.
pub fn validate_display_text(text: &str, max_bytes: usize) -> Result<(), Refusal<'static>> {
    if text.len() > max_bytes || has_controls(text) {
        Err(invalid())
    } else {
        Ok(())
    }
}

fn signing_credential_id(id: &str) -> bool {
    id.strip_prefix("signing:")
        .is_some_and(|suffix| !suffix.is_empty())
        && validate_display_text(id, 256).is_ok()
}

/// Quote the executed argv, not a shell command supplied by the agent. Controls
/// use ANSI-C quotes so the card never contains invisible control/format bytes.
pub fn quote_argv<S: AsRef<str>>(argv: &[S]) -> Result<String, Refusal<'static>> {
    let mut command = String::new();
    for arg in argv {
        if !command.is_empty() {
            command.push(' ');
        }
        let arg = arg.as_ref();
        if has_controls(arg) {
            command.push_str("$'");
            for ch in arg.chars() {
                if has_controls(ch.encode_utf8(&mut [0; 4])) {
                    use std::fmt::Write;
                    let n = ch as u32;
                    if n <= 0x7f {
                        write!(command, "\\x{n:02x}").expect("String write");
                    } else if n <= 0xffff {
                        write!(command, "\\u{n:04x}").expect("String write");
                    } else {
                        write!(command, "\\U{n:08x}").expect("String write");
                    }
                } else {
                    if matches!(ch, '\\' | '\'') {
                        command.push('\\');
                    }
                    command.push(ch);
                }
            }
            command.push('\'');
        } else if !arg.is_empty()
            && arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
        {
            command.push_str(arg);
        } else {
            command.push('\'');
            command.push_str(&arg.replace('\'', "'\\''"));
            command.push('\'');
        }
        if command.len() > MAX_COMMAND_BYTES {
            return Err(Refusal::SecretCommandTooLong);
        }
    }
    if argv.is_empty() {
        return Err(invalid());
    }
    Ok(command)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SudoTarget {
    pub user: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshTarget {
    pub user: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "HttpsProxyTarget", into = "HttpsProxyTarget")]
pub struct ProxyTarget {
    pub host: String,
    pub path: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpsProxyTarget {
    scheme: HttpsScheme,
    host: String,
    path: String,
}

impl From<ProxyTarget> for HttpsProxyTarget {
    fn from(target: ProxyTarget) -> Self {
        Self {
            scheme: HttpsScheme::Value,
            host: target.host,
            path: target.path,
        }
    }
}

impl From<HttpsProxyTarget> for ProxyTarget {
    fn from(target: HttpsProxyTarget) -> Self {
        Self {
            host: target.host,
            path: target.path,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undoable {
    Yes,
    No,
    Unknown,
}

pub struct Command<'a> {
    pub argv: &'a [String],
    pub workdir: &'a str,
}

pub struct SudoDetails<'a> {
    pub purpose: &'a str,
    pub expects: &'a str,
    pub undoable: Undoable,
}

// Separate closed structs prevent sudo-only fields, the sudo secret name, or
// AFT card prose from leaking into SSH and proxy requests.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Params {
    Sudo(SudoParams),
    Ssh(SshParams),
    Proxy(ProxyParams),
    ProgramInput(program_input::Params),
}

#[path = "program_input_wire.rs"]
pub mod program_input;

macro_rules! wire_literal {
    ($name:ident, $value:literal) => {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        enum $name {
            #[serde(rename = $value)]
            Value,
        }
    };
}
wire_literal!(SudoProgram, "sudo");
wire_literal!(SudoUse, "sudo_password");
wire_literal!(HttpsScheme, "https");

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SudoParams {
    name: SudoProgram,
    stamp: ScopeStamp,
    target: SudoLocalUse,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SudoLocalUse {
    program: SudoProgram,
    r#use: SudoUse,
    command: String,
    target: SudoTarget,
    workdir: String,
    purpose: String,
    expects: String,
    undoable: Undoable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshParams {
    stamp: ScopeStamp,
    command: String,
    target: SshTarget,
    workdir: String,
    key: String,
    data: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProxyParams {
    // Only absence selects by target; null is not a nameless request.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "proxy_name"
    )]
    name: Option<String>,
    stamp: ScopeStamp,
    target: ProxyTarget,
}

fn proxy_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

/// A validated request. Fields stay private so it cannot be changed after the
/// pre-send checks, including when a caller retries after approval.
#[derive(Clone, Debug)]
pub struct Request(Params);

impl Request {
    pub fn sudo_password(
        stamp: &ScopeStamp,
        command: Command<'_>,
        target: SudoTarget,
        details: SudoDetails<'_>,
    ) -> Result<Self, Refusal<'static>> {
        Self::checked(Params::Sudo(SudoParams {
            name: SudoProgram::Value,
            stamp: stamp.clone(),
            target: SudoLocalUse {
                program: SudoProgram::Value,
                r#use: SudoUse::Value,
                command: quote_argv(command.argv)?,
                target,
                workdir: command.workdir.into(),
                purpose: details.purpose.into(),
                expects: details.expects.into(),
                undoable: details.undoable,
            },
        }))
    }

    /// `data` is the opaque SSH userauth payload. The SSH agent caller must
    /// validate its session id, user and host-key binding before building a request.
    pub fn ssh_sign(
        stamp: &ScopeStamp,
        command: Command<'_>,
        target: SshTarget,
        key: &str,
        data: &[u8],
    ) -> Result<Self, Refusal<'static>> {
        Self::checked(Params::Ssh(SshParams {
            stamp: stamp.clone(),
            command: quote_argv(command.argv)?,
            target,
            workdir: command.workdir.into(),
            key: key.into(),
            data: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data),
        }))
    }

    pub fn proxy(stamp: &ScopeStamp, target: ProxyTarget) -> Result<Self, Refusal<'static>> {
        Self::checked(Params::Proxy(ProxyParams {
            name: None,
            stamp: stamp.clone(),
            target,
        }))
    }

    pub fn proxy_named(
        stamp: &ScopeStamp,
        name: &str,
        target: ProxyTarget,
    ) -> Result<Self, Refusal<'static>> {
        Self::checked(Params::Proxy(ProxyParams {
            name: Some(name.into()),
            stamp: stamp.clone(),
            target,
        }))
    }

    fn checked(params: Params) -> Result<Self, Refusal<'static>> {
        let (command, workdir) = match &params {
            Params::Sudo(p) => (&p.target.command, &p.target.workdir),
            Params::Ssh(p) => (&p.command, &p.workdir),
            Params::Proxy(p) => {
                return (valid_proxy_target(&p.target)
                    && p.name
                        .as_ref()
                        .is_none_or(|name| !name.is_empty() && !has_controls(name)))
                .then_some(Self(params))
                .ok_or_else(invalid);
            }
            Params::ProgramInput(p) => {
                p.check().map_err(|_| invalid())?;
                return Ok(Self(params));
            }
        };
        if command.len() > MAX_COMMAND_BYTES {
            return Err(Refusal::SecretCommandTooLong);
        }
        if workdir.len() > MAX_WORKDIR_BYTES {
            return Err(Refusal::SecretRequestInvalid {
                reason: SecretRequestInvalidReason::WorkingFolderTooLong,
            });
        }
        if let Params::Sudo(p) = &params {
            let p = &p.target;
            if p.purpose.len() > MAX_SUDO_TEXT_BYTES || p.expects.len() > MAX_SUDO_TEXT_BYTES {
                return Err(Refusal::SecretRequestInvalid {
                    reason: SecretRequestInvalidReason::SudoTextTooLong,
                });
            }
            if validate_display_text(&p.purpose, MAX_SUDO_TEXT_BYTES).is_err()
                || validate_display_text(&p.expects, MAX_SUDO_TEXT_BYTES).is_err()
            {
                return Err(Refusal::SecretRequestInvalid {
                    reason: SecretRequestInvalidReason::SudoTextControlCharacters,
                });
            }
        }
        if command.is_empty()
            || validate_display_text(command, MAX_COMMAND_BYTES).is_err()
            || validate_display_text(workdir, MAX_WORKDIR_BYTES).is_err()
            || !absolute_workdir(workdir)
        {
            return Err(invalid());
        }
        let valid = match &params {
            Params::Sudo(p) => valid_user(&p.target.target.user),
            Params::Ssh(p) => {
                valid_user(&p.target.user)
                    && valid_host(&p.target.host)
                    && p.target.port != 0
                    && signing_credential_id(&p.key)
                    && decode_material(&p.data).is_ok()
            }
            Params::Proxy(_) | Params::ProgramInput(_) => unreachable!(),
        };
        valid.then_some(Self(params)).ok_or_else(invalid)
    }

    pub fn to_params(&self) -> Value {
        let mut params = serde_json::to_value(&self.0).expect("validated request serializes");
        if !matches!(self.0, Params::Proxy(_) | Params::ProgramInput(_)) {
            // ScopeStamp normally omits empty attributes, but the local-use
            // contract pins an explicit empty object.
            params["stamp"]
                .as_object_mut()
                .expect("stamp is an object")
                .entry("attributes")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
        params.sort_all_objects();
        params
    }

    /// The program the request is for, as named in agent-facing refusals.
    pub fn program(&self) -> super::refusal::Program {
        match &self.0 {
            Params::Sudo(_) => super::refusal::Program::Sudo,
            Params::Ssh(_) => super::refusal::Program::Ssh,
            Params::Proxy(_) => super::refusal::Program::Git,
            Params::ProgramInput(_) => super::refusal::Program::Door,
        }
    }

    pub fn is_ssh_sign(&self) -> bool {
        matches!(self.0, Params::Ssh(_))
    }

    pub fn is_program_input(&self) -> bool {
        matches!(self.0, Params::ProgramInput(_))
    }
}

fn absolute_workdir(path: &str) -> bool {
    // Requests can describe Windows callers even when a fake runs on Unix.
    path.starts_with('/')
        || path.starts_with(r"\\")
        || (path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && path.as_bytes().get(1) == Some(&b':')
            && matches!(path.as_bytes().get(2), Some(b'/' | b'\\')))
}

fn valid_user(user: &str) -> bool {
    (1..=32).contains(&user.len())
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || !host.is_ascii() || host.ends_with('.') {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.to_string() == host;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn valid_proxy_target(target: &ProxyTarget) -> bool {
    valid_host(&target.host)
        && target.path.starts_with('/')
        && !target.path.contains(['%', '?', '#', '\\'])
        && !has_controls(&target.path)
        && target.path[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

pub(crate) const MAX_BASIC_USERNAME_BYTES: usize = 128;

/// RFC 7617's user-id must not contain the colon separating it from the token.
pub fn authorization_basic_user(location: &str) -> Result<&str, Refusal<'static>> {
    let user = location
        .strip_prefix("authorization_basic:")
        .ok_or_else(invalid)?;
    if !(1..=MAX_BASIC_USERNAME_BYTES).contains(&user.len())
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
    {
        return Err(invalid());
    }
    Ok(user)
}

#[derive(Debug)]
pub enum Grant {
    SudoPassword(Material),
    ProgramInput(Material),
    /// Bound to the key of the request by the request-addressed transport, not
    /// by a reply member. Before handing the signature to SSH, the SSH agent
    /// must verify it against the public key it advertised.
    Ssh {
        key: String,
        signature: Material,
    },
    Proxy(ReleasedApiKey),
}

#[derive(Debug)]
pub enum Answer {
    ApprovalRequired(ApprovalRequest),
    /// The vault files the approval card itself. If the card is open, repeat
    /// the same request.
    CardFiled(FiledCard),
    Granted(Grant),
    NotFound,
    Ambiguous,
    LocalProgramsDisabled,
    ProgramInputRefused(super::refusal::program_input::Reason),
}

#[derive(Deserialize)]
#[serde(transparent)]
struct WipedText(String);

impl Drop for WipedText {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    result: Option<Response>,
    code: Option<String>,
    message: Option<WipedText>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    status: Option<String>,
    kind: Option<String>,
    r#use: Option<String>,
    value: Option<WipedText>,
    signature_b64url: Option<WipedText>,
    key_b64url: Option<WipedText>,
    location: Option<String>,
    request_id: Option<String>,
    statement_b64url: Option<String>,
    expires_at_ms: Option<u64>,
    error: Option<ResultError>,
}

/// Members that AFT doesn't know are ignored here: a refusal releases nothing.
#[derive(Deserialize)]
struct ResultError {
    code: String,
    class: String,
    #[serde(default, deserialize_with = "crate::secret::wire::read_reasons")]
    reason: crate::secret::wire::Reasons,
}

fn decode_material(text: &str) -> Result<Material, Refusal<'static>> {
    let mut bytes = zeroize::Zeroizing::new(vec![0; base64::decoded_len_estimate(text.len())]);
    let length = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode_slice(text, &mut bytes)
        .map_err(|_| invalid())?;
    bytes.truncate(length);
    Ok(Material::new(std::mem::take(&mut *bytes)))
}

/// Decode only the answer to this request, so a released token can never be
/// mistaken for a sudo password. No reply-supplied detail enters a refusal.
pub fn decode_answer(request: &Request, bytes: &[u8]) -> Result<Answer, Refusal<'static>> {
    if request.is_program_input() {
        return program_input::decode_answer(bytes);
    }
    if let Some(card) = crate::secret::wire::filed_card(bytes)
        .or_else(|| crate::secret::wire::filed_card_result(bytes))
    {
        return Ok(Answer::CardFiled(card));
    }
    // Explicit null is never an omitted member in either contract.
    // The shape visitor rejects null without retaining string values.
    reject_nulls(bytes)?;
    // Detect transport framing without buffering a second copy of secret text.
    // The tagged vectors contain inner bodies; live transports may wrap them.
    #[derive(Deserialize)]
    struct Framing {
        result: Option<serde::de::IgnoredAny>,
        code: Option<serde::de::IgnoredAny>,
    }
    let framing: Framing = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let response = if framing.result.is_some() || framing.code.is_some() {
        let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        match (envelope.result, envelope.code, envelope.message) {
            (Some(result), None, None) => result,
            (None, Some(code), Some(_)) if code == "invalid_params" => return Err(invalid()),
            _ => return Err(Refusal::SecretApprovalUnavailable),
        }
    } else {
        serde_json::from_slice::<Response>(bytes).map_err(|_| invalid())?
    };
    let count = [
        response.status.is_some(),
        response.kind.is_some(),
        response.r#use.is_some(),
        response.value.is_some(),
        response.signature_b64url.is_some(),
        response.key_b64url.is_some(),
        response.location.is_some(),
        response.request_id.is_some(),
        response.statement_b64url.is_some(),
        response.expires_at_ms.is_some(),
        response.error.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if let Some(error) = response.error {
        if count != 1 {
            return Err(invalid());
        }
        // Basic user-id limits use the shared vault class, not the local-program
        // command-length refusal. Never tell the caller its command was too long.
        if matches!(request.0, Params::Proxy(_))
            && error.code == "limit_exceeded"
            && error.class == "context_overflow"
        {
            return Err(invalid());
        }
        if error.class != "permanent" {
            return Err(invalid());
        }
        return match error.code.as_str() {
            "not_found"
                if error.reason.not_found
                    == Some(crate::secret::NotFoundReason::ComputerRemoved) =>
            {
                Err(Refusal::SecretComputerRemoved)
            }
            "not_found" => Ok(Answer::NotFound),
            "ambiguous" => Ok(Answer::Ambiguous),
            "invalid_params" => Err(invalid()),
            "limit_exceeded" if !matches!(request.0, Params::Proxy(_)) => {
                Err(Refusal::SecretCommandTooLong)
            }
            "secret_local_programs_disabled" => Ok(Answer::LocalProgramsDisabled),
            "secret_basic_auth_disabled" => Err(Refusal::SecretApprovalUnavailable),
            _ => Err(Refusal::SecretApprovalUnavailable),
        };
    }
    if response.status.as_deref() == Some("approval_required") && count == 4 {
        let request_id = response.request_id.ok_or_else(invalid)?;
        const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        if request_id.len() != 26
            || !matches!(request_id.as_bytes()[0], b'0'..=b'7')
            || !request_id.bytes().all(|b| CROCKFORD.contains(&b))
        {
            return Err(invalid());
        }
        let statement_b64url = response.statement_b64url.ok_or_else(invalid)?;
        decode_material(&statement_b64url)?;
        return Ok(Answer::ApprovalRequired(ApprovalRequest {
            request_id,
            statement_b64url,
            expires_at_ms: response.expires_at_ms.ok_or_else(invalid)?,
        }));
    }
    let grant = match (
        &request.0,
        response.status.as_deref(),
        response.kind.as_deref(),
        count,
    ) {
        (Params::Sudo(_), Some("released"), Some("local_program"), 4)
            if response.r#use.as_deref() == Some("sudo_password") =>
        {
            let mut value = response.value.ok_or_else(invalid)?;
            Grant::SudoPassword(Material::new(std::mem::take(&mut value.0).into_bytes()))
        }
        (Params::Ssh(p), Some("signed"), None, 2) => Grant::Ssh {
            key: p.key.clone(),
            signature: decode_material(&response.signature_b64url.ok_or_else(invalid)?.0)?,
        },
        (Params::Proxy(_), Some("released"), Some("agent_api_key"), 4) => {
            let location = response.location.ok_or_else(invalid)?;
            authorization_basic_user(&location)?;
            Grant::Proxy(ReleasedApiKey::new(
                location,
                decode_material(&response.key_b64url.ok_or_else(invalid)?.0)?,
            ))
        }
        _ => return Err(invalid()),
    };
    Ok(Answer::Granted(grant))
}

/// Why the vault released nothing, for a reply that [`decode_answer`] refused.
/// It keeps the vault's code only, so the result can be logged.
pub fn fault(bytes: &[u8]) -> VaultFault {
    #[derive(Deserialize)]
    struct Fault {
        code: WipedText,
        class: Option<WipedText>,
        #[serde(default, deserialize_with = "crate::secret::wire::read_reasons")]
        reason: crate::secret::wire::Reasons,
    }
    #[derive(Deserialize)]
    struct Body {
        error: Option<Fault>,
        code: Option<WipedText>,
    }
    #[derive(Deserialize)]
    struct Reply {
        result: Body,
    }
    let body = serde_json::from_slice::<Reply>(bytes)
        .map(|reply| reply.result)
        .or_else(|_| serde_json::from_slice::<Body>(bytes));
    let code = |code: &WipedText| crate::secret::wire::vault_code(&code.0).to_owned();
    match body {
        Ok(Body {
            error: Some(error), ..
        }) => VaultFault::Refused {
            code: code(&error.code),
            transient: error
                .class
                .as_ref()
                .is_some_and(|class| class.0 == "transient"),
            reason: error.reason.card,
        },
        Ok(Body {
            code: Some(text), ..
        }) => VaultFault::Refused {
            code: code(&text),
            transient: false,
            reason: None,
        },
        _ => VaultFault::UnreadableReply,
    }
}

fn reject_nulls(bytes: &[u8]) -> Result<(), Refusal<'static>> {
    struct NonNull;
    impl<'de> Deserialize<'de> for NonNull {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = NonNull;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a non-null value")
                }
                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<NonNull, E> {
                    Ok(NonNull)
                }
                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<NonNull, E> {
                    Ok(NonNull)
                }
                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<NonNull, E> {
                    Ok(NonNull)
                }
                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<NonNull, E> {
                    Ok(NonNull)
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut a: A,
                ) -> Result<NonNull, A::Error> {
                    while a.next_element::<NonNull>()?.is_some() {}
                    Ok(NonNull)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut a: A,
                ) -> Result<NonNull, A::Error> {
                    while a.next_key::<serde::de::IgnoredAny>()?.is_some() {
                        a.next_value::<NonNull>()?;
                    }
                    Ok(NonNull)
                }
            }
            d.deserialize_any(Visitor)
        }
    }
    serde_json::from_slice::<NonNull>(bytes)
        .map(|_| ())
        .map_err(|_| invalid())
}

/// Strict, in-memory contract stand-in. It handles authorization and invented
/// material only: it cannot sign arbitrary data or verify a caller's process.
#[cfg(any(test, feature = "test-support", feature = "test-hooks"))]
pub mod fake {
    use super::*;
    use crate::secret::vault::{now_ms, SecretUseTransport};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Duration {
        Once,
        Hour,
        Session,
    }

    pub enum Record {
        Sudo {
            target: SudoTarget,
            password: Material,
        },
        Ssh {
            target: SshTarget,
            credential_id: String,
            signature: Material,
        },
        Proxy {
            target: ProxyTarget,
            location: String,
            token: Material,
        },
    }

    struct GrantState {
        record: usize,
        stamp: Value,
        duration: Duration,
        expires: u64,
        once_request: Option<Value>,
        local_triple: Option<Value>,
    }

    struct Pending {
        record: usize,
        request: Request,
        approval: ApprovalRequest,
    }

    #[derive(Default)]
    struct State {
        records: Vec<Record>,
        grants: Vec<GrantState>,
        pending: Vec<Pending>,
        next_id: u64,
        files_cards: Option<bool>,
        card_lifetime_ms: Option<u64>,
        names_no_end: bool,
        next_reply: Option<Value>,
    }

    #[derive(Default)]
    pub struct StrictVault(Mutex<State>);

    fn local_triple(request: &Request) -> Option<Value> {
        match &request.0 {
            Params::Sudo(params) => {
                Some(json!({"program":"sudo","use":"sudo_password","target":params.target.target}))
            }
            Params::Ssh(params) => Some(
                json!({"program":"ssh","use":"ssh_sign","target":params.target,"key":params.key}),
            ),
            Params::Proxy(_) | Params::ProgramInput(_) => None,
        }
    }

    impl StrictVault {
        pub fn deposit(&self, record: Record) -> Result<(), Refusal<'static>> {
            let valid = match &record {
                Record::Sudo { target, password } => {
                    valid_user(&target.user) && std::str::from_utf8(password.expose()).is_ok()
                }
                Record::Ssh {
                    target,
                    credential_id,
                    ..
                } => {
                    valid_user(&target.user)
                        && valid_host(&target.host)
                        && target.port != 0
                        && signing_credential_id(credential_id)
                }
                Record::Proxy {
                    target, location, ..
                } => valid_proxy_target(target) && authorization_basic_user(location).is_ok(),
            };
            if !valid {
                return Err(invalid());
            }
            self.0.lock().unwrap().records.push(record);
            Ok(())
        }

        /// Behave like a vault that files its cards itself. One that can't
        /// save a card leaves out the card's id and expiry.
        pub fn files_cards(&self, saves_them: bool) {
            self.0.lock().unwrap().files_cards = Some(saves_them);
        }

        /// How long the next cards stay open. Without it they do for a minute.
        pub fn card_lifetime(&self, ms: u64) {
            self.0.lock().unwrap().card_lifetime_ms = Some(ms);
        }

        /// Leave the end out of the cards that this vault files itself.
        pub fn names_no_end(&self) {
            self.0.lock().unwrap().names_no_end = true;
        }

        /// The ids of the requests that wait for a person.
        pub fn open_requests(&self) -> Vec<String> {
            let state = self.0.lock().unwrap();
            state
                .pending
                .iter()
                .map(|pending| pending.approval.request_id.clone())
                .collect()
        }

        /// Answer the next request with this whole reply.
        pub fn reply_once(&self, reply: Value) {
            self.0.lock().unwrap().next_reply = Some(reply);
        }

        pub fn approve(&self, id: &str, duration: Duration) -> Result<(), Refusal<'static>> {
            let mut state = self.0.lock().unwrap();
            let index = state
                .pending
                .iter()
                .position(|p| p.approval.request_id == id)
                .ok_or_else(invalid)?;
            let pending = &state.pending[index];
            if pending.approval.expires_at_ms <= now_ms()
                || (matches!(pending.request.0, Params::Sudo(_)) && duration != Duration::Once)
            {
                return Err(invalid());
            }
            let grant = GrantState {
                record: pending.record,
                stamp: pending.request.to_params()["stamp"].clone(),
                duration,
                once_request: (duration == Duration::Once).then(|| pending.request.to_params()),
                local_triple: local_triple(&pending.request),
                expires: match duration {
                    Duration::Once => now_ms() + 600_000,
                    Duration::Hour => now_ms() + 3_600_000,
                    Duration::Session => u64::MAX,
                },
            };
            state.grants.push(grant);
            state.pending.remove(index);
            Ok(())
        }

        fn answer(&self, params: Value) -> Value {
            let Ok(params) = serde_json::from_value::<Params>(params) else {
                return format_refused();
            };
            let request = match Request::checked(params) {
                Ok(request) => request,
                Err(Refusal::SecretCommandTooLong) => return refusal("limit_exceeded"),
                Err(_) => return format_refused(),
            };
            let stamp = request.to_params()["stamp"].clone();
            if stamp["owner_authorized"] != true {
                return refusal("not_found");
            }
            // Selection and the grant check share this lock, just as the real
            // vault selects the unnamed record inside its grant transaction.
            let mut state = self.0.lock().unwrap();
            if let Some(reply) = state.next_reply.take() {
                return reply;
            }
            let files_cards = state.files_cards;
            let names_no_end = state.names_no_end;
            let approval_reply = |approval: &ApprovalRequest| match files_cards {
                None => approval_reply(approval),
                Some(false) => json!({"result":{"status":"approval_required"}}),
                Some(true) if names_no_end => json!({"result":{"status":"approval_required",
                    "request_id":approval.request_id}}),
                Some(true) => json!({"result":{"status":"approval_required",
                    "request_id":approval.request_id, "expires_at_ms":approval.expires_at_ms}}),
            };
            let candidates: Vec<_> = state
                .records
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    let matches = match (&request.0, r) {
                        (Params::Sudo(p), Record::Sudo { target, .. }) => {
                            p.target.target == *target
                        }
                        (
                            Params::Ssh(p),
                            Record::Ssh {
                                target,
                                credential_id,
                                ..
                            },
                        ) => p.target == *target && p.key == *credential_id,
                        (Params::Proxy(p), Record::Proxy { target, .. }) => {
                            p.target.host == target.host
                                && (p.target.path == target.path
                                    || p.target
                                        .path
                                        .strip_prefix(&target.path)
                                        .is_some_and(|s| s.starts_with('/')))
                        }
                        _ => false,
                    };
                    matches.then_some(i)
                })
                .collect();
            let record = match candidates.as_slice() {
                [] => return refusal("not_found"),
                [index] => *index,
                _ => return refusal("ambiguous"),
            };
            if let Some(index) = state.grants.iter().position(|g| {
                g.record == record
                    && g.stamp == stamp
                    && g.expires > now_ms()
                    && g.local_triple == local_triple(&request)
                    && g.once_request
                        .as_ref()
                        .is_none_or(|approved| *approved == request.to_params())
            }) {
                if state.grants[index].duration == Duration::Once {
                    state.grants.remove(index);
                }
                let result = match &state.records[record] {
                    Record::Sudo { password, .. } => {
                        json!({"status":"released","kind":"local_program","use":"sudo_password","value":std::str::from_utf8(password.expose()).expect("fake password is UTF-8")})
                    }
                    Record::Ssh { signature, .. } => {
                        json!({"status":"signed","signature_b64url":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.expose())})
                    }
                    Record::Proxy {
                        location, token, ..
                    } => {
                        json!({"status":"released","kind":"agent_api_key","location":location,"key_b64url":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token.expose())})
                    }
                };
                return json!({"result":result});
            }
            if let Some(pending) = state.pending.iter().find(|p| {
                p.record == record
                    && p.request.to_params() == request.to_params()
                    && p.approval.expires_at_ms > now_ms()
            }) {
                return approval_reply(&pending.approval);
            }
            state.next_id += 1;
            let request_id = format!("{:026}", state.next_id);
            let expires_at_ms = now_ms() + state.card_lifetime_ms.unwrap_or(60_000);
            let mut statement = match &request.0 {
                Params::Sudo(p) => serde_json::to_value(&p.target).unwrap(),
                _ => request.to_params(),
            };
            statement.as_object_mut().unwrap().remove("stamp");
            statement.as_object_mut().unwrap().remove("data");
            statement["v"] = json!("ck-secret-local-use-statement/v1");
            statement["request_id"] = json!(request_id);
            statement["member_id"] = json!("fake-member");
            statement["agent_id"] = stamp["attributes"]["agent_id"].clone();
            let owner = if stamp["owner"]["kind"] == "reserved" {
                format!("reserved:{}", stamp["owner"]["module_id"].as_str().unwrap())
            } else {
                stamp["owner"]["kind"].as_str().unwrap().to_owned()
            };
            statement["scope"] = json!({"owner":owner,"kind":stamp["kind"],"ref":stamp["ref"],"epoch":stamp["scope_epoch"]});
            statement["coverage"] = json!("scope");
            statement["durations"] = if matches!(request.0, Params::Sudo(_)) {
                json!(["once"])
            } else {
                json!(["once", "hour", "session"])
            };
            statement["request_expires_at_ms"] = json!(expires_at_ms);
            match &state.records[record] {
                Record::Sudo { .. } => {
                    statement["secret"] = json!({"name":"sudo","kind":"local_program","incarnation":"fake-incarnation"})
                }
                Record::Ssh { credential_id, .. } => {
                    statement["program"] = json!("ssh");
                    statement["use"] = json!("ssh_sign");
                    statement["key"] = json!({"credential_id":credential_id,"incarnation":"fake-incarnation","fingerprint":"SHA256:fake"});
                }
                Record::Proxy {
                    target, location, ..
                } => {
                    statement = json!({
                        "v":"ck-secret-use-statement/v1",
                        "request_id":request_id,
                        "member_id":statement["member_id"],
                        "agent_id":statement["agent_id"],
                        "scope":statement["scope"],
                        "coverage":statement["coverage"],
                        "durations":statement["durations"],
                        "request_expires_at_ms":expires_at_ms,
                        "secret":{"name":"fake-proxy","kind":"agent_api_key","incarnation":"fake-incarnation"},
                        "use":{"host":target.host,"path_prefix":target.path,"location":location},
                    });
                }
            }
            let approval = ApprovalRequest {
                request_id,
                // The fixed ASCII member names and integer-only values make
                // this compact sorted encoding the vault's canonical JSON.
                statement_b64url: base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(aft_base::feature_config::canonical_json(&statement)),
                expires_at_ms,
            };
            let reply = approval_reply(&approval);
            state.pending.push(Pending {
                record,
                request,
                approval,
            });
            reply
        }
    }

    #[cfg(test)]
    mod contract_tests {
        use super::*;

        fn stamp() -> ScopeStamp {
            serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"worker","ref":"fake-agent","scope_epoch":7,"owner_authorized":true})).unwrap()
        }

        fn ssh(key: &str, command: &str) -> Result<Request, Refusal<'static>> {
            Request::ssh_sign(
                &stamp(),
                Command {
                    argv: &[command.to_owned()],
                    workdir: "/work",
                },
                SshTarget {
                    user: "alice".into(),
                    host: "example.test".into(),
                    port: 22,
                },
                key,
                b"verified-userauth",
            )
        }

        #[test]
        fn signing_ids_and_once_grant_expiry_follow_the_vault_contract() {
            let fake = StrictVault::default();
            for key in [
                "not-signing".to_owned(),
                "signing:".to_owned(),
                format!("signing:{}", "x".repeat(249)),
            ] {
                assert!(ssh(&key, "ssh").is_err());
                assert!(fake
                    .deposit(Record::Ssh {
                        target: SshTarget {
                            user: "alice".into(),
                            host: "example.test".into(),
                            port: 22
                        },
                        credential_id: key,
                        signature: Material::new(vec![1])
                    })
                    .is_err());
            }
            fake.deposit(Record::Ssh {
                target: SshTarget {
                    user: "alice".into(),
                    host: "example.test".into(),
                    port: 22,
                },
                credential_id: "signing:valid".into(),
                signature: Material::new(vec![1]),
            })
            .unwrap();
            let request = ssh("signing:valid", "ssh").unwrap();
            let Answer::ApprovalRequired(pending) = decode_answer(
                &request,
                &fake.secret_ssh_sign(request.to_params()).unwrap(),
            )
            .unwrap() else {
                panic!("approval")
            };
            let before = now_ms();
            fake.approve(&pending.request_id, Duration::Once).unwrap();
            let after = now_ms();
            let mut state = fake.0.lock().unwrap();
            assert!(state.grants[0]
                .once_request
                .as_ref()
                .unwrap()
                .get("purpose")
                .is_none());
            assert!(state.grants[0]
                .local_triple
                .as_ref()
                .unwrap()
                .get("purpose")
                .is_none());
            let expiry = state.grants[0].expires;
            assert!((before + 600_000..=after + 600_000).contains(&expiry));
            state.grants[0].expires = now_ms();
            drop(state);
            assert!(matches!(
                decode_answer(
                    &request,
                    &fake.secret_ssh_sign(request.to_params()).unwrap()
                )
                .unwrap(),
                Answer::ApprovalRequired(_)
            ));
        }

        #[test]
        fn hour_and_session_grants_bind_the_triple_not_command_text() {
            for duration in [Duration::Hour, Duration::Session] {
                let fake = StrictVault::default();
                for key in ["signing:one", "signing:two"] {
                    fake.deposit(Record::Ssh {
                        target: SshTarget {
                            user: "alice".into(),
                            host: "example.test".into(),
                            port: 22,
                        },
                        credential_id: key.into(),
                        signature: Material::new(vec![1]),
                    })
                    .unwrap();
                }
                let request = ssh("signing:one", "first").unwrap();
                let Answer::ApprovalRequired(pending) = decode_answer(
                    &request,
                    &fake.secret_ssh_sign(request.to_params()).unwrap(),
                )
                .unwrap() else {
                    panic!("approval")
                };
                fake.approve(&pending.request_id, duration).unwrap();
                assert!(fake.0.lock().unwrap().grants[0]
                    .local_triple
                    .as_ref()
                    .unwrap()
                    .get("purpose")
                    .is_none());
                let same_triple = ssh("signing:one", "different-command").unwrap();
                assert!(matches!(
                    decode_answer(
                        &same_triple,
                        &fake.secret_ssh_sign(same_triple.to_params()).unwrap()
                    )
                    .unwrap(),
                    Answer::Granted(_)
                ));
                let other_key = ssh("signing:two", "first").unwrap();
                assert!(matches!(
                    decode_answer(
                        &other_key,
                        &fake.secret_ssh_sign(other_key.to_params()).unwrap()
                    )
                    .unwrap(),
                    Answer::ApprovalRequired(_)
                ));
            }
        }
    }

    fn approval_reply(approval: &ApprovalRequest) -> Value {
        json!({"result":{"status":"approval_required","request_id":approval.request_id,"statement_b64url":approval.statement_b64url,"expires_at_ms":approval.expires_at_ms}})
    }

    fn refusal(code: &str) -> Value {
        json!({"result":{"error":{"code":code,"class":"permanent"}}})
    }

    fn format_refused() -> Value {
        json!({"code":"invalid_params","message":"invalid request format"})
    }

    impl SecretUseTransport for StrictVault {
        fn secret_local_use(
            &self,
            request: &crate::local_secret::statement::Request,
        ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            if request.is_ssh_sign() {
                self.secret_ssh_sign(request.to_params())
            } else {
                self.secret_use(request.to_params())
            }
        }
        fn secret_use(&self, params: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            if serde_json::from_value::<SshParams>(params.clone()).is_ok() {
                return Ok(zeroize::Zeroizing::new(
                    serde_json::to_vec(&format_refused()).unwrap(),
                ));
            }
            Ok(zeroize::Zeroizing::new(
                serde_json::to_vec(&self.answer(params)).unwrap(),
            ))
        }

        fn secret_ssh_sign(&self, params: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            let reply = if serde_json::from_value::<SshParams>(params.clone()).is_ok() {
                self.answer(params)
            } else {
                format_refused()
            };
            Ok(zeroize::Zeroizing::new(serde_json::to_vec(&reply).unwrap()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::vault::{SecretUseTransport, SubcSecretVault};
    use fake::{Duration, Record, StrictVault};
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn stamp() -> ScopeStamp {
        serde_json::from_value(json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"H","scope_epoch":7,"kind":"head",
            "attributes":{"agent_id":"agent-A"},"owner_authorized":true
        }))
        .unwrap()
    }

    fn sudo() -> Request {
        sudo_fields(
            &[
                "/usr/bin/sudo".into(),
                "-A".into(),
                "-k".into(),
                "id".into(),
            ],
            "/work",
            "inspect",
            "prints the uid",
        )
        .unwrap()
    }

    fn sudo_fields(
        argv: &[String],
        workdir: &str,
        purpose: &str,
        expects: &str,
    ) -> Result<Request, Refusal<'static>> {
        Request::sudo_password(
            &stamp(),
            Command { argv, workdir },
            SudoTarget {
                user: "root".into(),
            },
            SudoDetails {
                purpose,
                expects,
                undoable: Undoable::Unknown,
            },
        )
    }

    fn ssh(target: SshTarget) -> Result<Request, Refusal<'static>> {
        Request::ssh_sign(
            &stamp(),
            Command {
                argv: &["ssh".into(), "alice@x.test".into()],
                workdir: "/work",
            },
            target,
            "signing:cred-1",
            b"validated-userauth",
        )
    }

    fn ssh_target() -> SshTarget {
        SshTarget {
            user: "alice".into(),
            host: "x.test".into(),
            port: 22,
        }
    }

    fn proxy_target() -> ProxyTarget {
        ProxyTarget {
            host: "x.test".into(),
            path: "/org/repo".into(),
        }
    }

    fn proxy() -> Request {
        Request::proxy(&stamp(), proxy_target()).unwrap()
    }

    fn fake_proxy() -> Arc<StrictVault> {
        let fake = Arc::new(StrictVault::default());
        fake.deposit(Record::Proxy {
            target: proxy_target(),
            location: "authorization_basic:bot".into(),
            token: Material::new(vec![b':', 0xff, 0]),
        })
        .unwrap();
        fake
    }

    fn approval(answer: Answer) -> ApprovalRequest {
        let Answer::ApprovalRequired(approval) = answer else {
            panic!("expected approval")
        };
        approval
    }

    fn vectors() -> Value {
        serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json"
        ))
        .unwrap()
    }

    fn sample<'a>(pack: &'a Value, lane: &str, name: &str) -> &'a Value {
        pack[lane]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["case"] == name)
            .unwrap()
    }

    fn sample_bytes(record: &Value) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(record["b64url"].as_str().unwrap())
            .unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&bytes)), record["sha256"]);
        if let Some(json) = record.get("json") {
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), *json);
        }
        bytes
    }

    fn basic_vectors() -> Value {
        serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/secret_basic_auth_vectors_v1/vectors.json"
        ))
        .unwrap()
    }

    fn basic_request(json: &Value) -> Request {
        let stamp = serde_json::from_value(json["stamp"].clone()).unwrap();
        let target = serde_json::from_value(json["target"].clone()).unwrap();
        match json.get("name") {
            Some(name) => Request::proxy_named(&stamp, name.as_str().unwrap(), target),
            None => Request::proxy(&stamp, target),
        }
        .unwrap()
    }

    #[test]
    fn tagged_basic_auth_pack_hashes_and_byte_records_are_pinned() {
        use sha2::{Digest, Sha256};
        let provenance =
            include_str!("../../../aft/tests/fixtures/secret_basic_auth_vectors_v1/PROVENANCE.md");
        let directory = aft_base::test_support::manifest_dir()
            .join("../aft/tests/fixtures/secret_basic_auth_vectors_v1");
        for (name, expected) in [
            (
                "vectors.json",
                "f126a8ccfee6756872eee829032aac6c94f4f17cea8fe3d1b984f1aa60917be7",
            ),
            (
                "README.md",
                "74bdde295fd35ce20cc6aac6675e06a35d10559ce6a7ffd925318dfab632ecc6",
            ),
            (
                "SHA256SUMS",
                "940e1876a2b17d01b7dd89fa07fdeb0aa3cc69d3c656c7c5f41487a842cd1106",
            ),
        ] {
            let bytes = std::fs::read(directory.join(name)).unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&bytes)), expected, "{name}");
            assert!(provenance.contains(&format!("| {name} | `{expected}` |")));
        }
        let sums = std::fs::read_to_string(directory.join("SHA256SUMS")).unwrap();
        assert_eq!(sums.lines().count(), 41);
        for line in sums.lines() {
            let (expected, name) = line.split_once("  ").unwrap();
            let bytes = std::fs::read(directory.join(name)).unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&bytes)), expected, "{name}");
        }
        fn records(value: &Value, directory: &std::path::Path) -> usize {
            match value {
                Value::Object(object) if object.contains_key("b64url") => {
                    assert_eq!(
                        sample_bytes(value),
                        std::fs::read(directory.join(value["file"].as_str().unwrap())).unwrap()
                    );
                    1
                }
                Value::Object(object) => object.values().map(|v| records(v, directory)).sum(),
                Value::Array(array) => array.iter().map(|v| records(v, directory)).sum(),
                _ => 0,
            }
        }
        assert_eq!(records(&basic_vectors(), &directory), 40);
    }

    fn assert_basic_answer(answer: Answer, case: &Value, pending: bool) {
        if pending {
            let approval = approval(answer);
            assert_eq!(
                approval.request_id,
                case["approval_required"]["json"]["request_id"]
            );
            assert_eq!(approval.expires_at_ms, 1_700_000_600_000);
            assert_eq!(approval.statement_b64url, case["statement"]["b64url"]);
        } else {
            let Answer::Granted(Grant::Proxy(key)) = answer else {
                panic!("expected Basic token release");
            };
            let (location, token) = key.into_parts();
            assert_eq!(location, "authorization_basic:git");
            assert_eq!(authorization_basic_user(&location).unwrap(), "git");
            assert_eq!(token.expose(), b"\x00\xff:\ntoken");
            assert!(!format!("{token:?}").contains("token"));
        }
    }

    #[test]
    fn tagged_basic_auth_named_and_nameless_requests_and_replies() {
        let pack = basic_vectors();
        for case in pack["cases"].as_array().unwrap() {
            let request = basic_request(&case["request"]["json"]);
            assert_eq!(request.to_params(), case["request"]["json"]);
            assert_eq!(
                serde_json::to_vec(&request.to_params()).unwrap(),
                sample_bytes(&case["request"])
            );
            for (lane, pending) in [("approval_required", true), ("release", false)] {
                assert_basic_answer(
                    decode_answer(&request, &sample_bytes(&case[lane])).unwrap(),
                    case,
                    pending,
                );
                let client = SubcSecretVault::new(Arc::new(SampleTransport {
                    request: request.to_params(),
                    reply: serde_json::to_vec(&json!({"result":case[lane]["json"]})).unwrap(),
                    ssh: false,
                }));
                assert_basic_answer(client.use_local_secret(&request).unwrap(), case, pending);
            }
        }
        let cases = pack["cases"].as_array().unwrap();
        for lane in ["statement", "approval_required", "release"] {
            assert_eq!(sample_bytes(&cases[0][lane]), sample_bytes(&cases[1][lane]));
        }
    }

    #[test]
    fn tagged_basic_auth_not_found_ambiguous_and_disabled() {
        let pack = basic_vectors();
        for lane in ["not_found", "ambiguous"] {
            let case = &pack[lane];
            let request = basic_request(&case["request"]["json"]);
            assert_eq!(
                serde_json::to_vec(&request.to_params()).unwrap(),
                sample_bytes(&case["request"])
            );
            let bytes = sample_bytes(&case["reply"]);
            for framed in [
                bytes,
                serde_json::to_vec(&json!({"result":case["reply"]["json"]})).unwrap(),
            ] {
                let answer = decode_answer(&request, &framed).unwrap();
                assert!(matches!(
                    (lane, answer),
                    ("not_found", Answer::NotFound) | ("ambiguous", Answer::Ambiguous)
                ));
            }
        }
        let request = basic_request(&pack["cases"][0]["request"]["json"]);
        for lane in ["deposit_reply", "put_reply"] {
            let reply = &pack["setting_off"][lane];
            assert_eq!(
                decode_answer(&request, &sample_bytes(reply)).unwrap_err(),
                Refusal::SecretApprovalUnavailable
            );
            let client = SubcSecretVault::new(Arc::new(SampleTransport {
                request: request.to_params(),
                reply: serde_json::to_vec(&json!({"result":reply["json"]})).unwrap(),
                ssh: false,
            }));
            assert_eq!(
                client.use_local_secret(&request).unwrap_err(),
                Refusal::SecretApprovalUnavailable
            );
        }
    }

    #[test]
    fn tagged_basic_auth_grammar_refusals_preserve_transport_lanes() {
        let pack = basic_vectors();
        let request = basic_request(&pack["cases"][1]["request"]["json"]);
        for case in pack["grammar"].as_array().unwrap() {
            let location = case["request"]["json"]["location"].as_str().unwrap();
            assert_eq!(authorization_basic_user(location).unwrap_err(), invalid());
            // Validation records are not transport replies. Use only the framing
            // documented by the producer for each validation code.
            let validation = &case["validation"]["json"];
            let refusal = match validation["code"].as_str().unwrap() {
                "invalid_params" => json!({"code":"invalid_params","message":"InvalidParams"}),
                "limit_exceeded" => {
                    json!({"error":{"code":"limit_exceeded","class":"context_overflow"}})
                }
                code => panic!("uncovered Basic grammar refusal {code}"),
            };
            assert_eq!(
                decode_answer(&request, &serde_json::to_vec(&refusal).unwrap()).unwrap_err(),
                invalid()
            );
            let release = json!({"status":"released","kind":"agent_api_key","location":location,"key_b64url":"AP86CnRva2Vu"});
            assert_eq!(
                decode_answer(&request, &serde_json::to_vec(&release).unwrap()).unwrap_err(),
                invalid()
            );
        }
        let mut params = request.to_params();
        params["name"] = Value::Null;
        assert!(serde_json::from_value::<Params>(params).is_err());
        assert!(Request::proxy_named(&stamp(), "", proxy_target()).is_err());
        for scheme in [json!("http"), json!("HTTPS"), Value::Null] {
            let mut params = request.to_params();
            params["target"]["scheme"] = scheme;
            assert!(serde_json::from_value::<Params>(params).is_err());
        }
        let mut params = request.to_params();
        params["target"].as_object_mut().unwrap().remove("scheme");
        assert!(serde_json::from_value::<Params>(params).is_err());
    }

    #[test]
    fn basic_auth_releases_reject_malformed_and_cross_use_material() {
        let pack = basic_vectors();
        let request = basic_request(&pack["cases"][0]["request"]["json"]);
        let release = &pack["cases"][0]["release"]["json"];
        for (field, value) in [
            ("key_b64url", json!("AQ==")),
            ("key_b64url", json!("AR")),
            ("key_b64url", Value::Null),
            ("location", json!("authorization_bearer")),
            ("location", json!("authorization_basic:user:password")),
            ("kind", json!("local_program")),
            ("status", json!("signed")),
            ("value", json!("not a token")),
        ] {
            let mut reply = release.clone();
            reply[field] = value;
            assert_eq!(
                decode_answer(&request, &serde_json::to_vec(&reply).unwrap()).unwrap_err(),
                invalid()
            );
        }
        assert!(decode_answer(&request, br#"{"status":"released","kind":"agent_api_key","location":"authorization_basic:git","key_b64url":"AQ","key_b64url":"Ag"}"#).is_err());
        assert_eq!(
            decode_answer(&request, &sample_bytes(&vectors()["cases"][0]["reply"])).unwrap_err(),
            invalid()
        );
    }

    fn sample_request(json: &Value) -> Request {
        let stamp = serde_json::from_value(json["stamp"].clone()).unwrap();
        let fields = if json.get("name").is_some() {
            &json["target"]
        } else {
            json
        };
        // The pinned commands have simple argv words. Building through the public
        // constructor also checks that quoting preserves their exact command bytes.
        let argv: Vec<String> = fields["command"]
            .as_str()
            .unwrap()
            .split(' ')
            .map(str::to_owned)
            .collect();
        let command = Command {
            argv: &argv,
            workdir: fields["workdir"].as_str().unwrap(),
        };
        if json.get("name").is_some() {
            Request::sudo_password(
                &stamp,
                command,
                serde_json::from_value(fields["target"].clone()).unwrap(),
                SudoDetails {
                    purpose: fields["purpose"].as_str().unwrap(),
                    expects: fields["expects"].as_str().unwrap(),
                    undoable: serde_json::from_value(fields["undoable"].clone()).unwrap(),
                },
            )
            .unwrap()
        } else {
            Request::ssh_sign(
                &stamp,
                command,
                serde_json::from_value(json["target"].clone()).unwrap(),
                json["key"].as_str().unwrap(),
                &base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(json["data"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap()
        }
    }

    struct SampleTransport {
        request: Value,
        reply: Vec<u8>,
        ssh: bool,
    }

    impl SampleTransport {
        fn reply(&self, params: Value, ssh: bool) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            assert_eq!(self.request, params);
            assert_eq!(
                self.ssh, ssh,
                "request must use the correct vault operation"
            );
            Ok(zeroize::Zeroizing::new(self.reply.clone()))
        }
    }

    impl SecretUseTransport for SampleTransport {
        fn secret_local_use(
            &self,
            request: &crate::local_secret::statement::Request,
        ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            if request.is_ssh_sign() {
                self.secret_ssh_sign(request.to_params())
            } else {
                self.secret_use(request.to_params())
            }
        }
        fn secret_use(&self, params: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            self.reply(params, false)
        }
        fn secret_ssh_sign(&self, params: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            self.reply(params, true)
        }
    }

    fn assert_sample_answer(answer: Answer, case: &Value, pending: bool) {
        if pending {
            let approval = approval(answer);
            let expected = &case["approval_required"]["json"];
            assert_eq!(approval.request_id, expected["request_id"]);
            assert_eq!(
                approval.expires_at_ms,
                expected["expires_at_ms"].as_u64().unwrap()
            );
            assert_eq!(approval.statement_b64url, case["statement"]["b64url"]);
            assert_eq!(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(&approval.statement_b64url)
                    .unwrap(),
                sample_bytes(&case["statement"])
            );
        } else {
            match answer {
                Answer::Granted(Grant::SudoPassword(password)) => {
                    assert_eq!(
                        password.expose(),
                        case["reply"]["json"]["value"].as_str().unwrap().as_bytes()
                    );
                }
                Answer::Granted(Grant::Ssh { key, signature }) => {
                    assert_eq!(key, case["request"]["json"]["key"]);
                    assert_eq!(
                        signature.expose(),
                        base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(case["reply"]["json"]["signature_b64url"].as_str().unwrap())
                            .unwrap()
                    );
                }
                _ => panic!("expected sample release/signature"),
            }
        }
    }

    fn check_sample_case(name: &str) {
        let pack = vectors();
        let case = sample(&pack, "cases", name);
        let request = sample_request(&case["request"]["json"]);
        assert_eq!(request.to_params(), case["request"]["json"]);
        assert_eq!(
            serde_json::to_vec(&request.to_params()).unwrap(),
            sample_bytes(&case["request"])
        );
        let decoded =
            Request::checked(serde_json::from_slice(&sample_bytes(&case["request"])).unwrap())
                .unwrap();
        assert_eq!(decoded.to_params(), request.to_params());
        if request.is_ssh_sign() {
            assert!(request.to_params().get("purpose").is_none());
            assert!(case["statement"]["json"].get("purpose").is_none());
        }
        for (lane, pending) in [("approval_required", true), ("reply", false)] {
            let bytes = sample_bytes(&case[lane]);
            assert_sample_answer(decode_answer(&request, &bytes).unwrap(), case, pending);
            let client = SubcSecretVault::new(Arc::new(SampleTransport {
                request: request.to_params(),
                reply: serde_json::to_vec(&json!({"result":case[lane]["json"]})).unwrap(),
                ssh: request.is_ssh_sign(),
            }));
            assert_sample_answer(client.use_local_secret(&request).unwrap(), case, pending);
        }

        let fake = Arc::new(StrictVault::default());
        if request.is_ssh_sign() {
            fake.deposit(Record::Ssh {
                target: serde_json::from_value(case["request"]["json"]["target"].clone()).unwrap(),
                credential_id: case["request"]["json"]["key"].as_str().unwrap().into(),
                signature: decode_material(
                    case["reply"]["json"]["signature_b64url"].as_str().unwrap(),
                )
                .unwrap(),
            })
            .unwrap();
        } else {
            fake.deposit(Record::Sudo {
                target: serde_json::from_value(case["request"]["json"]["target"]["target"].clone())
                    .unwrap(),
                password: Material::new(
                    case["reply"]["json"]["value"]
                        .as_str()
                        .unwrap()
                        .as_bytes()
                        .to_vec(),
                ),
            })
            .unwrap();
        }
        let client = SubcSecretVault::new(fake.clone());
        let pending = approval(client.use_local_secret(&request).unwrap());
        let statement: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&pending.statement_b64url)
                .unwrap(),
        )
        .unwrap();
        for member in [
            "v",
            "command",
            "target",
            "workdir",
            "program",
            "use",
            "scope",
            "coverage",
            "durations",
            "purpose",
            "expects",
            "undoable",
            "agent_id",
        ] {
            assert_eq!(
                statement.get(member),
                case["statement"]["json"].get(member),
                "{name}: {member}"
            );
        }
        assert!(statement.get("data").is_none());
        fake.approve(
            &pending.request_id,
            match case["approval"]["envelope"]["json"]["duration"]
                .as_str()
                .unwrap()
            {
                "once" => Duration::Once,
                "hour" => Duration::Hour,
                "session" => Duration::Session,
                _ => panic!("unexpected duration"),
            },
        )
        .unwrap();
        assert_sample_answer(client.use_local_secret(&request).unwrap(), case, false);
    }

    #[test]
    fn tagged_sudo_password_local() {
        check_sample_case("sudo_password-local");
    }

    #[test]
    fn tagged_sudo_password_forwarded() {
        check_sample_case("sudo_password-forwarded");
    }

    #[test]
    fn tagged_sudo_cases_remain_byte_identical_to_v1_1() {
        use sha2::{Digest, Sha256};
        let bytes =
            include_bytes!("../../../aft/tests/fixtures/secret_local_use_vectors_v1/vectors.json");
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            "daa5f74bcf8e5bcebe1ec6dd0137a4214dca19fceafe152438beb11f9bac965a"
        );
        let old: Value = serde_json::from_slice(bytes).unwrap();
        let current = vectors();
        for name in ["sudo_password-local", "sudo_password-forwarded"] {
            let case = sample(&current, "cases", name);
            let previous = sample(&old, "cases", name);
            assert_eq!(case, previous, "{name}");
            for lane in ["request", "statement", "approval_required", "reply"] {
                assert_eq!(sample_bytes(&case[lane]), sample_bytes(&previous[lane]));
            }
        }
        assert_eq!(current["deposit"], old["deposit"]);
        assert_eq!(current["sudo_hour_refused"], old["sudo_hour_refused"]);
    }

    #[test]
    fn ssh_requests_refuse_purpose_even_when_empty() {
        let request = ssh(ssh_target()).unwrap();
        let params = request.to_params();
        assert!(params.get("purpose").is_none());
        assert!(serde_json::from_value::<SshParams>(params.clone()).is_ok());
        for purpose in [json!(""), json!("administer server"), Value::Null] {
            let mut with_purpose = params.clone();
            with_purpose["purpose"] = purpose;
            assert!(serde_json::from_value::<Params>(with_purpose.clone()).is_err());
            let reply = StrictVault::default()
                .secret_ssh_sign(with_purpose)
                .unwrap();
            assert_eq!(decode_answer(&request, &reply).unwrap_err(), invalid());
        }
    }

    #[test]
    fn tagged_ssh_sign_local() {
        check_sample_case("ssh_sign-local");
    }

    #[test]
    fn tagged_ssh_sign_forwarded() {
        check_sample_case("ssh_sign-forwarded");
    }

    fn check_sample_refusal(name: &str) {
        let pack = vectors();
        let refusal = sample(&pack, "refusals", name);
        sample_bytes(&refusal["request"]);
        let request = sample_request(
            &sample(
                &pack,
                "cases",
                if refusal["operation"] == "secret.ssh_sign" {
                    "ssh_sign-local"
                } else {
                    "sudo_password-local"
                },
            )["request"]["json"],
        );
        // InvalidParams has only a generic transport Error lane. LimitExceeded's
        // local wire class is permanent, not the shared core context_overflow.
        // The producer deliberately does not invent body bytes for either case.
        let bytes = if refusal.get("reply").is_some() {
            sample_bytes(&refusal["reply"])
        } else if refusal["validation_error"] == "InvalidParams" {
            serde_json::to_vec(
                &json!({"code":refusal["code"],"message":refusal["validation_error"]}),
            )
            .unwrap()
        } else {
            assert_eq!(refusal["validation_error"], "LimitExceeded");
            serde_json::to_vec(&json!({"error":{"code":refusal["code"],"class":"permanent"}}))
                .unwrap()
        };
        match refusal["code"].as_str().unwrap() {
            "invalid_params" => assert_eq!(decode_answer(&request, &bytes).unwrap_err(), invalid()),
            "limit_exceeded" => assert_eq!(
                decode_answer(&request, &bytes).unwrap_err(),
                Refusal::SecretCommandTooLong
            ),
            "not_found" => assert!(matches!(
                decode_answer(&request, &bytes).unwrap(),
                Answer::NotFound
            )),
            "secret_local_programs_disabled" => {
                assert!(matches!(
                    decode_answer(&request, &bytes).unwrap(),
                    Answer::LocalProgramsDisabled
                ));
                let client = SubcSecretVault::new(Arc::new(SampleTransport {
                    request: request.to_params(),
                    reply: bytes,
                    ssh: request.is_ssh_sign(),
                }));
                assert_eq!(
                    client.use_local_secret(&request).unwrap_err(),
                    Refusal::SecretVaultFeatureOff {
                        program: request.program()
                    }
                );
            }
            code => panic!("uncovered refusal {code}"),
        }
        if matches!(
            name,
            "off-grammar-sudo-target"
                | "cc-command"
                | "cf-purpose"
                | "over-cap-command"
                | "off-grammar-ssh-target"
        ) {
            let fake = StrictVault::default();
            let bytes = if refusal["operation"] == "secret.ssh_sign" {
                fake.secret_ssh_sign(refusal["request"]["json"].clone())
                    .unwrap()
            } else {
                fake.secret_use(refusal["request"]["json"].clone()).unwrap()
            };
            assert_eq!(
                decode_answer(&request, &bytes).unwrap_err(),
                if name == "over-cap-command" {
                    Refusal::SecretCommandTooLong
                } else {
                    invalid()
                }
            );
        }
    }

    macro_rules! refusal_test {
        ($test:ident, $case:literal) => {
            #[test]
            fn $test() {
                check_sample_refusal($case);
            }
        };
    }
    refusal_test!(tagged_off_grammar_sudo_target, "off-grammar-sudo-target");
    refusal_test!(tagged_cc_command, "cc-command");
    refusal_test!(tagged_cf_purpose, "cf-purpose");
    refusal_test!(tagged_over_cap_command, "over-cap-command");
    refusal_test!(tagged_off_grammar_ssh_target, "off-grammar-ssh-target");
    refusal_test!(tagged_non_userauth_data, "non-userauth-data");
    refusal_test!(tagged_wrong_user, "wrong-user");
    refusal_test!(tagged_unmarked_key, "unmarked-key");
    refusal_test!(tagged_setting_off_sudo, "setting-off-sudo");
    refusal_test!(tagged_setting_off_ssh, "setting-off-ssh");
    refusal_test!(
        tagged_setting_off_deposit_replay,
        "setting-off-deposit-replay"
    );

    #[test]
    fn tagged_pack_hashes_and_byte_records_are_pinned() {
        use sha2::{Digest, Sha256};
        let provenance =
            include_str!("../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/PROVENANCE.md");
        for (name, bytes, expected) in [
            (
                "vectors.json",
                include_bytes!(
                    "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/vectors.json"
                )
                .as_slice(),
                "02b6c9a5cff3f67434e9d74a6d510ca9ee81c7118002b3767dfe6250359f1e18",
            ),
            (
                "README.md",
                include_bytes!(
                    "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/README.md"
                )
                .as_slice(),
                "c798ff7263fa698244c03a1e7ace792fe483e59882bc7d859f47666ba44ae780",
            ),
            (
                "SHA256SUMS",
                include_bytes!(
                    "../../../aft/tests/fixtures/secret_local_use_vectors_v1_2/SHA256SUMS"
                )
                .as_slice(),
                "6d5d00f897425709b1796813ae1d40b654da2092c40152e803d79e3c7ddb0b56",
            ),
        ] {
            assert_eq!(format!("{:x}", Sha256::digest(bytes)), expected, "{name}");
            assert!(provenance.contains(&format!("| {name} | `{expected}` |")));
        }
        fn records(value: &Value) -> usize {
            match value {
                Value::Object(object) if object.contains_key("b64url") => {
                    sample_bytes(value);
                    1
                }
                Value::Object(object) => object.values().map(records).sum(),
                Value::Array(array) => array.iter().map(records).sum(),
                _ => 0,
            }
        }
        assert_eq!(records(&vectors()), 47);
    }

    #[test]
    fn tagged_phone_deposit_preserves_sent_order_and_password_bytes() {
        let pack = vectors();
        let sent = &pack["deposit"]["request"]["json"];
        let stored: Value =
            serde_json::from_str(pack["deposit"]["stored_scope_json"].as_str().unwrap()).unwrap();
        assert_eq!(sent["targets"].as_array().unwrap().len(), 2);
        let mut targets = sent["targets"].as_array().unwrap().clone();
        assert_ne!(json!(targets), stored["targets"]);
        targets.sort_by(|a, b| a["user"].as_str().cmp(&b["user"].as_str()));
        assert_eq!(json!(targets), stored["targets"]);
        for member in ["program", "use"] {
            assert_eq!(sent[member], stored[member]);
        }
        let case = sample(&pack, "cases", "sudo_password-local");
        let password = case["reply"]["json"]["value"].as_str().unwrap().as_bytes();
        assert!(sample_bytes(&pack["deposit"]["plaintext"]).ends_with(password));
        assert!(sample_bytes(&pack["deposit"]["sealed_body"]).ends_with(password));
    }

    #[test]
    fn tagged_phone_listing_exposes_only_local_use_triples() {
        let pack = vectors();
        let list = &pack["list"]["json"];
        for (i, case) in pack["cases"].as_array().unwrap().iter().enumerate() {
            let grant = if i < 2 {
                &list["secrets"][0]["grants"][i]
            } else {
                &list["ssh_keys"][0]["grants"][i - 2]
            };
            let statement = &case["statement"]["json"];
            assert_eq!(grant["local_use"].as_object().unwrap().len(), 3);
            for member in ["program", "use", "target"] {
                assert_eq!(grant["local_use"][member], statement[member]);
            }
            assert_eq!(
                grant["duration"],
                case["approval"]["envelope"]["json"]["duration"]
            );
            assert_eq!(
                grant["expires_at_ms"],
                case["approval"]["envelope"]["json"]["grant_expires_at_ms"]
            );
            assert!(grant.get("command").is_none());
            assert!(grant.get("purpose").is_none());
            assert_eq!(
                case["approval"]["envelope"]["json"]["items"][0]["statement_sha256"],
                case["statement"]["sha256"]
            );
            assert_eq!(
                case["approval"]["reply"]["json"]["results"][0]["request_id"],
                statement["request_id"]
            );
            assert_eq!(
                case["approval"]["reply"]["json"]["results"][0]["outcome"],
                "granted"
            );
        }
        let ssh = &sample(&pack, "cases", "ssh_sign-local")["statement"]["json"]["key"];
        for member in ["credential_id", "fingerprint", "incarnation"] {
            assert_eq!(list["ssh_keys"][0][member], ssh[member]);
        }
    }

    #[test]
    fn tagged_sudo_hour_is_not_an_offered_duration() {
        let pack = vectors();
        let refused = &pack["sudo_hour_refused"];
        let case = sample(&pack, "cases", "sudo_password-local");
        assert!(!case["statement"]["json"]["durations"]
            .as_array()
            .unwrap()
            .contains(&refused["envelope"]["json"]["duration"]));
        assert_eq!(
            refused["envelope"]["json"]["items"],
            case["approval"]["envelope"]["json"]["items"]
        );
        assert_eq!(
            refused["reply"]["json"]["results"][0]["request_id"],
            case["statement"]["json"]["request_id"]
        );
        assert_eq!(refused["reply"]["json"]["results"][0]["outcome"], "refused");
        assert_eq!(
            refused["reply"]["json"]["results"][0]["code"],
            "approval_invalid"
        );
    }

    #[test]
    fn ssh_route_is_unavailable_until_transport_implements_it() {
        let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
        let client = SubcSecretVault::new(transport.clone());
        assert_eq!(
            client
                .use_local_secret(&ssh(ssh_target()).unwrap())
                .unwrap_err(),
            Refusal::SecretApprovalUnavailable
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unknown_refusal_codes_stay_unavailable() {
        for value in [
            json!({"code":"future_vault_error","message":"must not escape"}),
            json!({"error":{"code":"future_vault_error","class":"permanent"}}),
        ] {
            assert_eq!(
                decode_answer(&sudo(), &serde_json::to_vec(&value).unwrap()).unwrap_err(),
                Refusal::SecretApprovalUnavailable
            );
        }
        assert_eq!(
            decode_answer(
                &sudo(),
                br#"{"error":{"code":"limit_exceeded","class":"context_overflow"}}"#
            )
            .unwrap_err(),
            invalid()
        );
    }

    #[test]
    fn exact_attested_members_and_no_card_prose() {
        assert_eq!(
            sudo().to_params(),
            json!({
                "name":"sudo","stamp":stamp(),"target":{"program":"sudo","use":"sudo_password",
                "command":"/usr/bin/sudo -A -k id","target":{"user":"root"},
                "workdir":"/work","purpose":"inspect","expects":"prints the uid","undoable":"unknown"}
            })
        );
        assert_eq!(
            ssh(ssh_target()).unwrap().to_params(),
            json!({
                "stamp":stamp(),"command":"ssh alice@x.test",
                "target":{"user":"alice","host":"x.test","port":22},"workdir":"/work","key":"signing:cred-1",
                "data":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"validated-userauth")
            })
        );
        assert_eq!(
            proxy().to_params(),
            json!({"stamp":stamp(),"target":{"scheme":"https","host":"x.test","path":"/org/repo"}})
        );
    }

    #[test]
    fn argv_quotes_literal_shell_syntax_and_all_control_categories() {
        assert_eq!(
            quote_argv(&["ssh", "", "my file", "a'b", "$HOME", "a\\b"]).unwrap(),
            "ssh '' 'my file' 'a'\\''b' '$HOME' 'a\\b'"
        );
        assert_eq!(
            quote_argv(&["ssh", "a\n\u{202e}'\\b"]).unwrap(),
            "ssh $'a\\x0a\\u202e\\'\\\\b'"
        );
        // C1 controls and soft hyphen need Unicode escapes, not single-byte
        // hex escapes, to reconstruct their original UTF-8 argv bytes.
        assert_eq!(quote_argv(&["\u{85}\u{ad}"]).unwrap(), "$'\\u0085\\u00ad'");
        // Line and paragraph separators render as line breaks on the card.
        assert_eq!(
            quote_argv(&["echo", "a\u{2028}b\u{2029}"]).unwrap(),
            "echo $'a\\u2028b\\u2029'"
        );
        assert!(has_controls("/tmp/fake\u{2028}Runs as: root"));
        assert!(has_controls("purpose\u{2029}"));
        let controls = (0..=31).chain(127..=159).chain([
            0xad, 0x61c, 0x6dd, 0x70f, 0x890, 0x891, 0x8e2, 0x180e, 0x200b, 0x200f, 0x202a, 0x202e,
            0x2060, 0x2064, 0x2066, 0x206f, 0xfeff, 0xfff9, 0xfffb, 0x110bd, 0x110cd, 0x13430,
            0x1343f, 0x1bca0, 0x1bca3, 0x1d173, 0x1d17a, 0xe0001, 0xe0020, 0xe007f,
        ]);
        for n in controls {
            let text = char::from_u32(n).unwrap().to_string();
            let quoted = quote_argv(&[text.clone()]).unwrap();
            let expected = if n <= 0x7f {
                format!("$'\\x{n:02x}'")
            } else if n <= 0xffff {
                format!("$'\\u{n:04x}'")
            } else {
                format!("$'\\U{n:08x}'")
            };
            assert_eq!(quoted, expected, "U+{n:04X}");
            assert!(!quoted.contains(&text));
        }
    }

    struct CountingTransport(AtomicUsize);
    impl SecretUseTransport for CountingTransport {
        fn secret_local_use(
            &self,
            request: &crate::local_secret::statement::Request,
        ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            if request.is_ssh_sign() {
                self.secret_ssh_sign(request.to_params())
            } else {
                self.secret_use(request.to_params())
            }
        }
        fn secret_use(&self, _: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("must not send".into())
        }
    }

    #[test]
    fn byte_caps_and_control_reasons_precede_every_send() {
        use SecretRequestInvalidReason::*;
        let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
        let client = SubcSecretVault::new(transport.clone());
        let argv = ["id".into()];
        let cases = [
            (
                sudo_fields(&["é".repeat(1024)], "/", "", ""),
                Refusal::SecretCommandTooLong,
            ),
            (
                sudo_fields(&["\u{202e}".repeat(342)], "/", "", ""),
                Refusal::SecretCommandTooLong,
            ),
            (
                sudo_fields(&argv, &format!("/{}", "a".repeat(1024)), "", ""),
                Refusal::SecretRequestInvalid {
                    reason: WorkingFolderTooLong,
                },
            ),
            (
                sudo_fields(&argv, "/", &"é".repeat(257), ""),
                Refusal::SecretRequestInvalid {
                    reason: SudoTextTooLong,
                },
            ),
            (
                sudo_fields(&argv, "/", "", &"a".repeat(513)),
                Refusal::SecretRequestInvalid {
                    reason: SudoTextTooLong,
                },
            ),
            (
                sudo_fields(&argv, "/", "line\n", ""),
                Refusal::SecretRequestInvalid {
                    reason: SudoTextControlCharacters,
                },
            ),
            (
                sudo_fields(&argv, "/", "", "hidden\u{202e}"),
                Refusal::SecretRequestInvalid {
                    reason: SudoTextControlCharacters,
                },
            ),
            (
                sudo_fields(&argv, "/", "\u{e0001}", ""),
                Refusal::SecretRequestInvalid {
                    reason: SudoTextControlCharacters,
                },
            ),
        ];
        for (request, expected) in cases {
            assert_eq!(
                request
                    .and_then(|r| client.use_local_secret(&r))
                    .unwrap_err(),
                expected
            );
        }
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
        assert_eq!(quote_argv(&["a".repeat(2048)]).unwrap().len(), 2048);
        assert!(sudo_fields(
            &argv,
            &format!("/{}", "a".repeat(1023)),
            &"é".repeat(256),
            &"a".repeat(512)
        )
        .is_ok());
        for dir in ["/work", r"C:\work", r"\\server\share\work"] {
            assert!(sudo_fields(&argv, dir, "", "").is_ok(), "{dir}");
        }
        for dir in ["relative", "C:relative", "/bad\u{200b}"] {
            assert_eq!(sudo_fields(&argv, dir, "", "").unwrap_err(), invalid());
        }
    }

    #[test]
    fn target_grammar_edges_are_refused_without_normalization_or_send() {
        let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
        let client = SubcSecretVault::new(transport.clone());
        for user in [
            "",
            "-root",
            "with space",
            "a:b",
            "a@b",
            "é",
            &"a".repeat(33),
        ] {
            let mut p = sudo().to_params();
            p["target"]["target"]["user"] = json!(user);
            let request = Request::checked(serde_json::from_value(p).unwrap());
            assert_eq!(
                request
                    .and_then(|r| client.use_local_secret(&r))
                    .unwrap_err(),
                invalid(),
                "{user}"
            );
        }
        for user in ["root", "A_0.x-y", &"a".repeat(32)] {
            assert!(valid_user(user));
        }
        for host in [
            "",
            "X.test",
            "x.test.",
            "[::1]",
            "x.test:443",
            "xn--é.test",
            "x..test",
            "-x.test",
            "x-.test",
            "x_test",
            "a\u{200b}.test",
        ] {
            let request = ssh(SshTarget {
                host: host.into(),
                ..ssh_target()
            });
            assert_eq!(
                request
                    .and_then(|r| client.use_local_secret(&r))
                    .unwrap_err(),
                invalid(),
                "{host}"
            );
        }
        for host in [
            "x.test",
            "xn--bcher-kva.test",
            "localhost",
            "127.0.0.1",
            "2001:db8::1",
        ] {
            assert!(valid_host(host), "{host}");
        }
        for port in [1, 65535] {
            assert!(ssh(SshTarget {
                port,
                ..ssh_target()
            })
            .is_ok());
        }
        assert!(ssh(SshTarget {
            port: 0,
            ..ssh_target()
        })
        .is_err());
        for path in [
            "",
            "org/repo",
            "/.",
            "/..",
            "/org/../repo",
            "/org/./repo",
            "/org//repo",
            "/org/repo/",
            "/org/%72epo",
            "/org/repo?x",
            "/org/repo#x",
            "/org\\repo",
            "/org/\u{2066}",
        ] {
            let request = Request::proxy(
                &stamp(),
                ProxyTarget {
                    path: path.into(),
                    ..proxy_target()
                },
            );
            assert_eq!(
                request
                    .and_then(|r| client.use_local_secret(&r))
                    .unwrap_err(),
                invalid(),
                "{path}"
            );
        }
        for path in [
            "/org/repo",
            "/repo",
            "/org/repo.git",
            "/org/repo.git/child",
            "/org/répo",
        ] {
            assert!(
                Request::proxy(
                    &stamp(),
                    ProxyTarget {
                        path: path.into(),
                        ..proxy_target()
                    }
                )
                .is_ok(),
                "{path}"
            );
        }
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn basic_user_grammar_is_strict_at_deposit_and_reply() {
        for user in [
            "",
            "a:b",
            "with space",
            "é",
            "a/b",
            "a\n",
            "a\u{200b}",
            &"a".repeat(129),
        ] {
            let location = format!("authorization_basic:{user}");
            assert_eq!(
                StrictVault::default()
                    .deposit(Record::Proxy {
                        target: proxy_target(),
                        location: location.clone(),
                        token: Material::new(vec![1])
                    })
                    .unwrap_err(),
                invalid()
            );
            assert_eq!(decode_answer(&proxy(), &serde_json::to_vec(&json!({"result":{"status":"released","kind":"agent_api_key","location":location,"key_b64url":"AQ"}})).unwrap()).unwrap_err(), invalid());
        }
        for user in ["a", "AZaz09._@+-", &"a".repeat(128)] {
            assert_eq!(
                authorization_basic_user(&format!("authorization_basic:{user}")).unwrap(),
                user
            );
        }
    }

    #[test]
    fn fake_refuses_unknown_members_and_off_grammar_requests() {
        let fake = StrictVault::default();
        let request = sudo();
        let mut cases = Vec::new();
        for key in ["description", "inputs", "durations", "v"] {
            let mut p = request.to_params();
            p[key] = json!("extra");
            cases.push(p);
        }
        for (key, value) in [
            ("command", json!("id\u{202e}")),
            ("purpose", Value::Null),
            ("program", json!("git")),
            ("use", json!("git_token")),
        ] {
            let mut p = request.to_params();
            p["target"][key] = value;
            cases.push(p);
        }
        let mut p = proxy().to_params();
        p["target"]["port"] = json!(443);
        cases.push(p);
        let mut p = proxy().to_params();
        p["target"]["path"] = json!("org/repo.git");
        cases.push(p);
        let mut p = ssh(ssh_target()).unwrap().to_params();
        p["target"]["port"] = json!(65536);
        cases.push(p);
        let mut p = ssh(ssh_target()).unwrap().to_params();
        p["expects"] = json!("not allowed");
        cases.push(p);
        let mut p = request.to_params();
        p["name"] = json!("other");
        cases.push(p);
        let mut p = request.to_params();
        p["target"]["target"]["host"] = json!("x.test");
        cases.push(p);
        let mut p = request.to_params()["target"].clone();
        p["stamp"] = json!(stamp());
        cases.push(p);
        for params in cases {
            let bytes = fake.secret_use(params).unwrap();
            assert_eq!(decode_answer(&request, &bytes).unwrap_err(), invalid());
        }
        let ssh = ssh(ssh_target()).unwrap();
        assert_eq!(
            decode_answer(&ssh, &fake.secret_use(ssh.to_params()).unwrap()).unwrap_err(),
            invalid()
        );
        assert_eq!(
            decode_answer(
                &request,
                &fake.secret_ssh_sign(request.to_params()).unwrap()
            )
            .unwrap_err(),
            invalid()
        );
    }

    #[test]
    fn sudo_statement_offers_only_once_and_grant_is_consumed() {
        let fake = Arc::new(StrictVault::default());
        fake.deposit(Record::Sudo {
            target: SudoTarget {
                user: "root".into(),
            },
            password: Material::new(b"invented-password".to_vec()),
        })
        .unwrap();
        let client = SubcSecretVault::new(fake.clone());
        let request = sudo();
        let pending = approval(client.use_local_secret(&request).unwrap());
        let statement: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&pending.statement_b64url)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(statement["durations"], json!(["once"]));
        assert_eq!(
            statement["secret"],
            json!({"name":"sudo","kind":"local_program","incarnation":"fake-incarnation"})
        );
        assert_eq!(statement["command"], "/usr/bin/sudo -A -k id");
        assert!(statement.get("description").is_none());
        for duration in [Duration::Hour, Duration::Session] {
            assert_eq!(
                fake.approve(&pending.request_id, duration).unwrap_err(),
                invalid()
            );
        }
        fake.approve(&pending.request_id, Duration::Once).unwrap();
        let other_command = sudo_fields(
            &[
                "/usr/bin/sudo".into(),
                "-A".into(),
                "-k".into(),
                "whoami".into(),
            ],
            "/work",
            "inspect",
            "prints the uid",
        )
        .unwrap();
        assert!(matches!(
            client.use_local_secret(&other_command).unwrap(),
            Answer::ApprovalRequired(_)
        ));
        let Answer::Granted(Grant::SudoPassword(password)) =
            client.use_local_secret(&request).unwrap()
        else {
            panic!("password grant")
        };
        assert_eq!(password.expose(), b"invented-password");
        assert!(matches!(
            client.use_local_secret(&request).unwrap(),
            Answer::ApprovalRequired(_)
        ));
    }

    #[test]
    fn proxy_selection_and_grants_share_the_secret_prefix_and_scope() {
        let fake = fake_proxy();
        let client = SubcSecretVault::new(fake.clone());
        let pending = approval(client.use_local_secret(&proxy()).unwrap());
        fake.approve(&pending.request_id, Duration::Hour).unwrap();
        for path in ["/org/repo", "/org/repo/child"] {
            let request = Request::proxy(
                &stamp(),
                ProxyTarget {
                    path: path.into(),
                    ..proxy_target()
                },
            )
            .unwrap();
            let Answer::Granted(Grant::Proxy(key)) = client.use_local_secret(&request).unwrap()
            else {
                panic!("proxy grant")
            };
            assert_eq!(key.material(), &[b':', 0xff, 0]);
            assert_eq!(key.into_parts().0, "authorization_basic:bot");
        }
        for path in ["/org/repository", "/other/repo"] {
            let request = Request::proxy(
                &stamp(),
                ProxyTarget {
                    path: path.into(),
                    ..proxy_target()
                },
            )
            .unwrap();
            assert!(matches!(
                client.use_local_secret(&request).unwrap(),
                Answer::NotFound
            ));
        }
        let mut changed = serde_json::to_value(stamp()).unwrap();
        changed["scope_epoch"] = json!(8);
        let request =
            Request::proxy(&serde_json::from_value(changed).unwrap(), proxy_target()).unwrap();
        assert!(matches!(
            client.use_local_secret(&request).unwrap(),
            Answer::ApprovalRequired(_)
        ));
        fake.deposit(Record::Proxy {
            target: proxy_target(),
            location: "authorization_basic:second".into(),
            token: Material::new(vec![1]),
        })
        .unwrap();
        assert!(matches!(
            client.use_local_secret(&proxy()).unwrap(),
            Answer::Ambiguous
        ));
    }

    #[test]
    fn ssh_statement_names_only_the_enrolled_key_and_returns_invented_signature() {
        let fake = Arc::new(StrictVault::default());
        fake.deposit(Record::Ssh {
            target: ssh_target(),
            credential_id: "signing:cred-1".into(),
            signature: Material::new(b"invented-signature".to_vec()),
        })
        .unwrap();
        let client = SubcSecretVault::new(fake.clone());
        let request = ssh(ssh_target()).unwrap();
        let pending = approval(client.use_local_secret(&request).unwrap());
        let statement: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&pending.statement_b64url)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(statement["durations"], json!(["once", "hour", "session"]));
        assert_eq!(statement["key"]["credential_id"], "signing:cred-1");
        assert!(statement.get("secret").is_none());
        assert!(request.to_params().get("purpose").is_none());
        assert!(statement.get("purpose").is_none());
        assert!(statement.get("data").is_none());
        fake.approve(&pending.request_id, Duration::Session)
            .unwrap();
        let Answer::Granted(Grant::Ssh { key, signature }) =
            client.use_local_secret(&request).unwrap()
        else {
            panic!("signature grant")
        };
        assert_eq!(key, "signing:cred-1");
        assert_eq!(signature.expose(), b"invented-signature");
        assert!(matches!(
            client
                .use_local_secret(
                    &ssh(SshTarget {
                        host: "other.test".into(),
                        ..ssh_target()
                    })
                    .unwrap()
                )
                .unwrap(),
            Answer::NotFound
        ));
    }

    #[test]
    fn a_refusal_with_a_member_aft_does_not_know_keeps_its_code() {
        let reply = br#"{"result":{"error":{"class":"permanent","code":"not_found","reason":"unknown_name"}}}"#;
        assert!(matches!(
            decode_answer(&sudo(), reply).unwrap(),
            Answer::NotFound
        ));
    }

    #[test]
    fn a_card_the_vault_filed_reads_for_ssh_git_and_sudo_and_mixed_forms_are_refused() {
        const ID: &str = "00000000000000000000000001";
        for request in [sudo(), ssh(ssh_target()).unwrap(), proxy()] {
            for (result, id, expires) in [
                (json!({"status":"approval_required"}), None, None),
                (
                    json!({"status":"approval_required","request_id":ID,"expires_at_ms":9}),
                    Some(ID),
                    Some(9),
                ),
                (
                    json!({"status":"approval_required","later":null}),
                    None,
                    None,
                ),
            ] {
                for reply in [json!({"result":result}), result.clone()] {
                    let Answer::CardFiled(card) =
                        decode_answer(&request, &serde_json::to_vec(&reply).unwrap()).unwrap()
                    else {
                        panic!("{reply}")
                    };
                    assert_eq!(card.request_id.as_deref(), id);
                    assert_eq!(card.expires_at_ms, expires);
                }
            }
            for result in [
                json!({"status":"approval_required","statement_b64url":"e30"}),
                json!({"status":"approval_required","statement_b64url":"e30","expires_at_ms":1}),
                json!({"status":"approval_required","request_id":ID,"statement_b64url":"e30"}),
                json!({"status":"approval_required","request_id":ID,"statement_b64url":"e30","expires_at_ms":1,"later":1}),
                json!({"status":"approval_required","request_id":"bad"}),
                json!({"status":"approval_required","value":"password"}),
                json!({"status":"approval_required","signature_b64url":"AQ"}),
            ] {
                for reply in [json!({"result":result}), result.clone()] {
                    assert_eq!(
                        decode_answer(&request, &serde_json::to_vec(&reply).unwrap()).unwrap_err(),
                        invalid(),
                        "{reply}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_refused_reply_tells_the_log_a_code_and_nothing_else() {
        const PRIVATE: &str = "sk-Private-Text";
        for (reply, code) in [
            (
                json!({"result":{"error":{"code":"later_code","class":"transient"}}}),
                "later_code",
            ),
            (
                json!({"error":{"code":"later_code","class":"permanent"}}),
                "later_code",
            ),
            (
                json!({"result":{"error":{"code":PRIVATE,"class":"permanent"}}}),
                "unlisted",
            ),
            (
                json!({"code":"invalid_params","message":PRIVATE}),
                "invalid_params",
            ),
            (json!({"result":{"status":PRIVATE}}), "unreadable_reply"),
            (json!(PRIVATE), "unreadable_reply"),
        ] {
            let fault = fault(&serde_json::to_vec(&reply).unwrap());
            assert_eq!(fault.code(), code, "{reply}");
            assert!(!format!("{fault:?}").contains(PRIVATE));
        }
    }

    #[test]
    fn malformed_or_cross_use_replies_never_release_material() {
        let sudo = sudo();
        for value in [
            json!({"status":"released","kind":"local_program","use":"sudo_password","value":"password","note":"extra"}),
            json!({"status":"released","kind":"local_program","use":"ssh_sign","value":"password"}),
            json!({"status":"released","kind":"local_program","use":"sudo_password","value":"password","location":null}),
            json!({"status":"signed","signature_b64url":"AQ"}),
            json!({"result":{"status":"released","kind":"local_program","value_b64url":"AQ","note":"extra"}}),
            json!({"result":{"status":"released","kind":"local_program","value_b64url":"AQ=="}}),
            json!({"result":{"status":"released","kind":"local_program","value_b64url":"AR"}}),
            json!({"result":{"status":"released","kind":"local_program","value_b64url":"AQ","location":null}}),
            json!({"result":{"status":"released","kind":"agent_api_key","key_b64url":"AQ","location":"authorization_basic:bot"}}),
            json!({"result":{"error":{"code":"not_found","class":"permanent"},"status":"released"}}),
            json!({"result":{"status":"approval_required","request_id":"bad","statement_b64url":"e30","expires_at_ms":1}}),
            json!({"result":{"status":"approval_required","request_id":"00000000000000000000000001","statement_b64url":"e30=","expires_at_ms":1}}),
            json!({"code":"invalid_params","message":"must never echo this detail"}),
        ] {
            assert_eq!(
                decode_answer(&sudo, &serde_json::to_vec(&value).unwrap()).unwrap_err(),
                invalid()
            );
        }
        assert!(decode_answer(&sudo, br#"{"result":{"status":"released","kind":"local_program","value_b64url":"AQ","value_b64url":"Ag"}}"#).is_err());
        assert!(decode_answer(&sudo, br#"{"status":"released","kind":"local_program","use":"sudo_password","value":"one","value":"two"}"#).is_err());
        let ssh = ssh(ssh_target()).unwrap();
        for value in [
            json!({"status":"signed","signature_b64url":"AQ=="}),
            json!({"status":"signed","signature_b64url":"AR"}),
            json!({"status":"signed","signature_b64url":"AQ","key":"other"}),
            json!({"status":"released","kind":"ssh_sign","credential_id":"signing:cred-1"}),
            json!({"status":"released","kind":"local_program","use":"sudo_password","value":"password"}),
        ] {
            assert_eq!(
                decode_answer(&ssh, &serde_json::to_vec(&value).unwrap()).unwrap_err(),
                invalid()
            );
        }
    }
}
