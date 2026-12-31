//! The program-input variant of the scoped `secret.use` request.

use super::{decode_material, invalid, Answer, Grant, Refusal, Request};
use crate::local_secret::refusal::{program_input::Reason, NothingGiven, Program};
use crate::secret::wire_owned::{present, Text};
use crate::secret::{vault::Material, wire::ApprovalRequest};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::LazyLock;
use subc_protocol::scope::ScopeStamp;

pub const CAPABILITY: &str = "program-input/v1";
pub const MISSING_CAPABILITY: &str = "program-input/v1 unavailable";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Params {
    name: String,
    stamp: ScopeStamp,
    target: Target,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    r#use: Use,
    pub program: String,
    pub written: String,
    pub sha256: String,
    pub args: Vec<String>,
    pub workdir: String,
    pub start_id: String,
    pub purpose: String,
    expects: String,
    undoable: super::Undoable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Use {
    #[serde(rename = "program_input")]
    ProgramInput,
}

impl Target {
    pub fn new(
        program: String,
        written: String,
        sha256: String,
        args: Vec<String>,
        workdir: String,
        start_id: String,
        purpose: Option<&str>,
    ) -> Self {
        Self {
            r#use: Use::ProgramInput,
            program,
            written,
            sha256,
            args,
            workdir,
            start_id,
            purpose: purpose.unwrap_or("Not specified.").to_owned(),
            expects: "No reason given.".into(),
            undoable: super::Undoable::Unknown,
        }
    }

    pub fn check(&self) -> Result<(), Reason> {
        let paths = [&self.program, &self.written, &self.workdir];
        if self.args.len() > 64
            || self.args.iter().map(String::len).sum::<usize>() > 2048
            || paths.iter().any(|path| path.len() > 1024)
        {
            return Err(Reason::TooLong);
        }
        if paths.into_iter().chain(&self.args).any(|s| invisible(s)) {
            return Err(Reason::Unshowable);
        }
        if paths.iter().any(|path| {
            !Path::new(path).is_absolute() || path.split('/').any(|p| matches!(p, "." | ".."))
        }) {
            return Err(Reason::Refused("not_absolute"));
        }
        if !hex(&self.sha256, 64) || !hex(&self.start_id, 32) {
            return Err(Reason::Other(invalid()));
        }
        Ok(())
    }
}

pub(crate) fn invisible(text: &str) -> bool {
    static INVISIBLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"[[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\u{2800}\p{White_Space}]--[ ]]",
        )
        .unwrap()
    });
    INVISIBLE.is_match(text)
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl Params {
    pub(super) fn check(&self) -> Result<(), Reason> {
        if !secret_rules::placeholder::is_label(&self.name) {
            return Err(Reason::Other(invalid()));
        }
        self.target.check()
    }
}

impl Request {
    pub fn program_input(stamp: &ScopeStamp, label: &str, target: Target) -> Result<Self, Reason> {
        let params = Params {
            name: label.into(),
            stamp: stamp.clone(),
            target,
        };
        params.check()?;
        Ok(Self(super::Params::ProgramInput(params)))
    }

    /// Cancel only the start this checked request could have opened.
    pub fn program_input_cancel(&self) -> Option<Cancel> {
        let super::Params::ProgramInput(params) = &self.0 else {
            return None;
        };
        Some(Cancel {
            start_id: params.target.start_id.clone(),
            stamp: params.stamp.clone(),
        })
    }
}

/// A cancellation needs neither the label nor any of the command's arguments.
#[derive(Clone, Debug, Serialize)]
pub struct Cancel {
    pub start_id: String,
    pub stamp: ScopeStamp,
}

impl Cancel {
    pub(crate) fn checked_params(&self) -> Option<serde_json::Value> {
        hex(&self.start_id, 32).then(|| serde_json::json!(self))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelAnswer {
    Cancelled,
    NotOpen,
    Refused,
    Unavailable,
}

impl CancelAnswer {
    pub(crate) fn refusal(code: &str) -> Self {
        match code {
            "unknown_method" | "method_not_found" | "" => Self::Unavailable,
            _ => Self::Refused,
        }
    }

    pub(crate) fn decode(bytes: &[u8]) -> Self {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Status {
            Cancelled,
            NotOpen,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StatusOnly {
            status: Status,
        }
        #[derive(Deserialize)]
        struct Code {
            code: Text,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ErrorOnly {
            error: Code,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope<'a> {
            #[serde(borrow)]
            result: &'a serde_json::value::RawValue,
        }
        let body = serde_json::from_slice::<Envelope<'_>>(bytes)
            .map_or(bytes, |envelope| envelope.result.get().as_bytes());
        if let Ok(answer) = serde_json::from_slice::<StatusOnly>(body) {
            return match answer.status {
                Status::Cancelled => Self::Cancelled,
                Status::NotOpen => Self::NotOpen,
            };
        }
        if let Ok(error) = serde_json::from_slice::<ErrorOnly>(body) {
            return Self::refusal(error.error.code.as_str());
        }
        serde_json::from_slice::<Code>(body).map_or(Self::Unavailable, |error| {
            Self::refusal(error.code.as_str())
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    status: Text,
    kind: Text,
    r#use: Text,
    value: Text,
}

/// This answer releases nothing, so AFT ignores a member that it doesn't know:
/// a newer vault can say more without an older AFT misreading it.
#[derive(Deserialize)]
struct Approval {
    status: Text,
    #[serde(default, deserialize_with = "present")]
    reason: Option<Text>,
    #[serde(default, deserialize_with = "present")]
    request_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    expires_at_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    statement_b64url: Option<String>,
}

#[derive(Deserialize)]
struct Error {
    code: Text,
    class: Text,
    #[serde(default, deserialize_with = "present")]
    reason: Option<Text>,
}

// Borrow the envelope's result. An untagged enum would first copy every JSON
// string into serde's intermediate buffer, including the released password.
pub(super) fn decode_answer(bytes: &[u8]) -> Result<Answer, Refusal<'static>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope<'a> {
        #[serde(borrow)]
        result: &'a serde_json::value::RawValue,
    }
    #[derive(Deserialize)]
    struct Frame {
        #[serde(default, deserialize_with = "present")]
        result: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        code: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        error: Option<serde::de::IgnoredAny>,
        #[serde(default, deserialize_with = "present")]
        value: Option<serde::de::IgnoredAny>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ErrorOnly {
        error: Error,
    }
    let frame = |bytes| serde_json::from_slice::<Frame>(bytes).map_err(|_| invalid());
    let outer = frame(bytes)?;
    if outer.code.is_some() {
        return Err(invalid());
    }
    let bytes = if outer.result.is_some() {
        serde_json::from_slice::<Envelope<'_>>(bytes)
            .map_err(|_| invalid())?
            .result
            .get()
            .as_bytes()
    } else {
        bytes
    };
    let form = frame(bytes)?;
    let answer = if form.value.is_some() {
        let release: Release = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if release.status.as_str() != "released"
            || release.kind.as_str() != "agent_api_key"
            || release.r#use.as_str() != "program_input"
        {
            return Err(invalid());
        }
        if release.value.as_str().len() > 1024
            || release
                .value
                .as_str()
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
        {
            Answer::ProgramInputRefused(Reason::Unusable)
        } else {
            Answer::Granted(Grant::ProgramInput(Material::new(
                release.value.into_bytes(),
            )))
        }
    } else if form.error.is_some() {
        let ErrorOnly { error } = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let reason = error.reason.as_ref().map(Text::as_str);
        match (error.class.as_str(), error.code.as_str(), reason) {
            ("transient", "program_stale", None) => Answer::ProgramInputRefused(Reason::Stale),
            ("permanent", "program_not_listed", None) => {
                Answer::ProgramInputRefused(Reason::NotListed)
            }
            ("permanent", "program_changed", None) => Answer::ProgramInputRefused(Reason::Changed),
            ("permanent", "program_refused", Some(reason)) => {
                Answer::ProgramInputRefused(Reason::Refused(rule_code(reason)))
            }
            ("permanent", "program_value_unusable", None) => {
                Answer::ProgramInputRefused(Reason::Unusable)
            }
            ("permanent", "start_used", None) => Answer::ProgramInputRefused(Reason::StartUsed),
            ("permanent", "not_found", Some("unknown_name" | "no_fonso")) => {
                Answer::ProgramInputRefused(Reason::NoPassword)
            }
            ("permanent", "not_found", Some("computer_removed")) => {
                Answer::ProgramInputRefused(Reason::ComputerRemoved)
            }
            ("permanent", "secret_local_programs_disabled", _) => Answer::LocalProgramsDisabled,
            (_, "pending_limit", Some("declined")) => Answer::ProgramInputRefused(Reason::Declined),
            (_, "pending_limit", Some("expired")) => Answer::ProgramInputRefused(Reason::Expired),
            (_, "pending_limit", _) => Answer::ProgramInputRefused(Reason::TooManyOpen),
            (_, "limit_exceeded", _) => Answer::ProgramInputRefused(Reason::TooLong),
            (_, "invalid_params", _) => return Err(invalid()),
            ("transient", _, _) => {
                Answer::ProgramInputRefused(Reason::Other(Refusal::SecretApprovalUnavailable))
            }
            ("permanent", _, _) => Answer::ProgramInputRefused(Reason::Other(Refusal::nothing(
                Program::Door,
                NothingGiven::VaultRefusedUnasked,
            ))),
            _ => return Err(invalid()),
        }
    } else {
        let approval: Approval = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if approval.status.as_str() != "approval_required" {
            return Err(invalid());
        }
        match (
            approval.request_id,
            approval.expires_at_ms,
            approval.statement_b64url,
        ) {
            (Some(request_id), Some(expires_at_ms), Some(statement_b64url))
                if crate::secret::wire::is_ulid(&request_id) =>
            {
                decode_material(&statement_b64url)?;
                Answer::ApprovalRequired(ApprovalRequest {
                    request_id,
                    expires_at_ms,
                    statement_b64url,
                })
            }
            (None, None, None) => match approval.reason.as_ref().map(Text::as_str) {
                Some("no_app_can_show") => Answer::ProgramInputRefused(Reason::NoAppCanShow),
                _ => return Err(Refusal::SecretApprovalUnavailable),
            },
            (_, _, None) => Answer::CardFiled(
                crate::secret::wire::filed_card_result(bytes).ok_or_else(invalid)?,
            ),
            _ => return Err(invalid()),
        }
    };
    Ok(answer)
}

fn rule_code(reason: &str) -> &'static str {
    match reason {
        "script" => "script",
        "shell" => "shell",
        "interpreter" => "interpreter",
        "runs_programs" => "runs_programs",
        "passes_input_on" => "passes_input_on",
        "raises_rights" => "raises_rights",
        _ => "not_a_program",
    }
}

#[cfg(test)]
#[path = "program_input_recordings.rs"]
mod recordings;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    fn target() -> Target {
        Target::new(
            "/bin/reader".into(),
            "/opt/bin/reader".into(),
            "a".repeat(64),
            vec!["a b".into(), "".into()],
            "/work here".into(),
            "b".repeat(32),
            None,
        )
    }

    #[cfg(unix)]
    #[test]
    fn program_input_cancel_keeps_only_the_start_id_and_scope_stamp() {
        let stamp = serde_json::from_value(json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "kind":"head","ref":"head","scope_epoch":1,"owner_authorized":true,
        }))
        .unwrap();
        let use_request = Request::program_input(&stamp, "backup", target()).unwrap();
        assert_eq!(
            json!(use_request.program_input_cancel().unwrap()),
            json!({"start_id":"b".repeat(32), "stamp":stamp})
        );
    }

    #[test]
    fn program_input_cancel_requires_an_answer_from_a_vault_that_knows_the_method() {
        use CancelAnswer::*;
        for (body, expected) in [
            (r#"{"result":{"status":"cancelled"}}"#, Cancelled),
            (r#"{"status":"not_open"}"#, NotOpen),
            (
                r#"{"result":{"error":{"code":"invalid_params","class":"permanent"}}}"#,
                Refused,
            ),
            (r#"{"code":"invalid_params","message":""}"#, Refused),
            (r#"{"error":{"code":"unknown_method"}}"#, Unavailable),
            (r#"{"result":{"status":"unrecognized"}}"#, Unavailable),
        ] {
            assert_eq!(CancelAnswer::decode(body.as_bytes()), expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn program_input_wire_pins_request_and_card_bounds() {
        let stamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "head-example", "scope_epoch": 1, "kind": "head", "owner_authorized": true,
        }))
        .unwrap();
        let request = Request::program_input(&stamp, "backup", target()).unwrap();
        assert_eq!(
            request.to_params(),
            json!({
                "name": "backup", "stamp": stamp, "target": {
                    "use": "program_input", "program": "/bin/reader", "written": "/opt/bin/reader",
                    "sha256": "a".repeat(64), "args": ["a b", ""], "workdir": "/work here", "start_id": "b".repeat(32),
                    "purpose": "Not specified.", "expects": "No reason given.", "undoable": "unknown",
                }
            })
        );
        let mut sample = target();
        sample.args = vec!["a".repeat(32); 64];
        assert_eq!(sample.check(), Ok(()));
        sample.args[0].push('x');
        assert_eq!(sample.check(), Err(Reason::TooLong));
        sample.args = vec![String::new(); 65];
        assert_eq!(sample.check(), Err(Reason::TooLong));
        for ch in [
            '\n', '\t', '\x1b', '\u{202e}', '\u{034f}', '\u{2800}', '\u{2002}', '\u{fe0f}',
        ] {
            let mut sample = target();
            sample.args.push(ch.to_string());
            assert_eq!(sample.check(), Err(Reason::Unshowable), "{ch:?}");
            sample = target();
            sample.workdir.push(ch);
            assert_eq!(sample.check(), Err(Reason::Unshowable), "{ch:?}");
        }
        for path in ["relative", "/some/../folder", "/./folder"] {
            let mut sample = target();
            sample.written = path.into();
            assert_eq!(
                sample.check(),
                Err(Reason::Refused("not_absolute")),
                "{path}"
            );
        }
        let mut sample = target();
        sample.program = format!("/{}", "a".repeat(1023));
        assert_eq!(sample.check(), Ok(()));
        sample.program.push('a');
        assert_eq!(sample.check(), Err(Reason::TooLong));
    }

    #[test]
    fn program_input_wire_decodes_one_release_and_maps_vault_answers() {
        let release = br#"{"result":{"status":"released","kind":"agent_api_key","use":"program_input","value":"invented-password"}}"#;
        match decode_answer(release).unwrap() {
            Answer::Granted(Grant::ProgramInput(value)) => {
                assert_eq!(value.expose(), b"invented-password")
            }
            answer => panic!("expected a program-input release, got {answer:?}"),
        }
        let escaped = br#"{"status":"released","kind":"agent_api_key","use":"program_input","value":"a\"b\uD83C\uDF35"}"#;
        match decode_answer(escaped).unwrap() {
            Answer::Granted(Grant::ProgramInput(value)) => {
                assert_eq!(value.expose(), "a\"b🌵".as_bytes())
            }
            answer => panic!("expected a program-input release, got {answer:?}"),
        }
        for invalid in [
            r#"{"status":"released","kind":"local_program","use":"program_input","value":"invented"}"#,
            r#"{"status":"released","kind":"agent_api_key","use":"sudo_password","value":"invented"}"#,
            r#"{"status":"released","kind":"agent_api_key","use":"program_input","value":"invented","other":false}"#,
            r#"{"status":"released","kind":"agent_api_key","use":"program_input","value":"invented","value":"other"}"#,
            r#"{"status":"approval_required","request_id":null}"#,
        ] {
            assert!(decode_answer(invalid.as_bytes()).is_err(), "{invalid}");
        }
        assert!(matches!(
            decode_answer(br#"{"status":"approval_required"}"#),
            Err(Refusal::SecretApprovalUnavailable)
        ));
        assert!(matches!(decode_answer(br#"{"status":"approval_required","request_id":"0123456789ABCDEFGHJKMNPQRS","expires_at_ms":123}"#), Ok(Answer::CardFiled(_))));
        assert!(matches!(decode_answer(br#"{"status":"approval_required","request_id":"0123456789ABCDEFGHJKMNPQRS","expires_at_ms":123,"statement_b64url":"aGVsbG8"}"#), Ok(Answer::ApprovalRequired(_))));
        for (code, class, reason, expected) in [
            ("program_not_listed", "permanent", "", Reason::NotListed),
            ("program_changed", "permanent", "", Reason::Changed),
            (
                "program_refused",
                "permanent",
                "script",
                Reason::Refused("script"),
            ),
            (
                "program_refused",
                "permanent",
                "missing",
                Reason::Refused("not_a_program"),
            ),
            (
                "program_refused",
                "permanent",
                "unreviewed",
                Reason::Refused("not_a_program"),
            ),
            ("program_value_unusable", "permanent", "", Reason::Unusable),
            ("start_used", "permanent", "", Reason::StartUsed),
            ("program_stale", "transient", "", Reason::Stale),
            ("not_found", "permanent", "unknown_name", Reason::NoPassword),
            ("not_found", "permanent", "no_fonso", Reason::NoPassword),
            (
                "not_found",
                "permanent",
                "computer_removed",
                Reason::ComputerRemoved,
            ),
            ("limit_exceeded", "permanent", "", Reason::TooLong),
            ("pending_limit", "transient", "declined", Reason::Declined),
            ("pending_limit", "transient", "expired", Reason::Expired),
            ("pending_limit", "transient", "", Reason::TooManyOpen),
        ] {
            let mut error = json!({"code":code,"class":class});
            if !reason.is_empty() {
                error["reason"] = reason.into();
            }
            let raw = json!({"result":{"error":error}}).to_string();
            assert!(
                matches!(decode_answer(raw.as_bytes()), Ok(Answer::ProgramInputRefused(found)) if found == expected),
                "{raw}"
            );
        }
        for class in ["transient", "permanent", "wrong"] {
            let raw = json!({"error":{"code":"new_code","class":class}}).to_string();
            assert!(
                matches!(
                    decode_answer(raw.as_bytes()),
                    Ok(Answer::ProgramInputRefused(_)) | Err(_)
                ),
                "{raw}"
            );
        }
        let raw = json!({"status":"released","kind":"agent_api_key","use":"program_input","value":"line\nbreak"}).to_string();
        assert!(matches!(
            decode_answer(raw.as_bytes()),
            Ok(Answer::ProgramInputRefused(Reason::Unusable))
        ));
    }

    /// The Credential Vault's recording of the two answers for which no card
    /// was filed.
    #[test]
    fn an_answer_without_a_card_says_whether_an_app_could_show_it() {
        let recorded: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/program-input-unfiled-v1-pretag/unfiled.json"
        ))
        .unwrap();
        let read = |answer: &serde_json::Value| decode_answer(answer.to_string().as_bytes());
        assert!(matches!(
            read(&recorded["approvals_unavailable"]),
            Err(Refusal::SecretApprovalUnavailable)
        ));
        assert!(matches!(
            read(&recorded["no_app_can_show"]),
            Ok(Answer::ProgramInputRefused(Reason::NoAppCanShow))
        ));
        // What a later vault adds doesn't make the answer unreadable.
        for later in [
            json!({"status":"approval_required", "reason":"something_new"}),
            json!({"status":"approval_required", "detail":{"apps":[]}}),
        ] {
            assert!(matches!(
                read(&later),
                Err(Refusal::SecretApprovalUnavailable)
            ));
        }
    }
}
