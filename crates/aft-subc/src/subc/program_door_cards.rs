//! File and read the single-program version of a sandbox escape card. Unlike
//! a whole-command escape, its answer never mints a bash rerun grant.

use super::card_words as words;
use super::consent::sandbox_escape::{
    self, CardFields, CardKind, CardRequest, CommandNote, RequesterRecord,
};
use super::consent::{malformed, path_field, UNARY_TIMEOUT};
use super::{ConsentCall, ConsentError, ConsentTransport};
use aft_db::asked_programs::Broad;
use aft_engine::local_secret::program_door::decision::{Card, CardAnswer, NegativeAnswer};
use aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use subc_protocol::scope::ScopeSelector;

pub(super) const COMMAND_NOTE_CAPABILITY: &str = "sandbox-escape-command-note/v1";

/// Bind every request and read to the same authenticated command route.
pub struct DoorCards<'a> {
    pub transport: &'a dyn ConsentTransport,
    pub scope: ScopeSelector,
    pub project_root: PathBuf,
    pub session: String,
}

pub struct FiledCard {
    id: String,
    fields: CardFields,
}

impl FiledCard {
    pub fn elicitation_id(&self) -> &str {
        &self.id
    }
}

impl DoorCards<'_> {
    /// The caller owns the card lifetime. Save the returned ID before waiting
    /// so the open card can be withdrawn if the client leaves. Errors settle the
    /// start as unavailable, not as refusal by the person or as run-inside.
    pub async fn file(&self, card: &Card) -> Result<FiledCard, ConsentError> {
        let mut key = [0; 16];
        getrandom::fill(&mut key).map_err(|_| malformed("could not generate a door card key"))?;
        let key = format!("program-door-{:032x}", u128::from_be_bytes(key));
        let with_note = self.transport.sandbox_escape_command_note().await;
        let with_always = card.always.is_some() && self.transport.sandbox_escape_always().await;
        let request = request(card, key, with_note, with_always)?;
        let params = serde_json::to_value(&request)
            .map_err(|_| malformed("could not encode the door card"))?;
        let filed = self
            .transport
            .call(self.call("consent.request", params.clone(), UNARY_TIMEOUT))
            .await?;
        Ok(FiledCard {
            id: sandbox_escape::decode_elicitation_id(&params, &filed)?,
            fields: request.sandbox_escape,
        })
    }

    /// Read one answer or wait for at most `hold` for a state change. `None`
    /// means the record is still pending, not that it expired.
    pub async fn read(
        &self,
        card: &FiledCard,
        hold: Option<Duration>,
    ) -> Result<Option<CardAnswer>, ConsentError> {
        let mut params = json!({"elicitation_id": card.id});
        let (method, timeout) = if let Some(hold) = hold {
            params["timeout_ms"] = json!(hold.as_millis() as u64);
            ("consent.await", hold + UNARY_TIMEOUT)
        } else {
            ("consent.get", UNARY_TIMEOUT)
        };
        let record = self
            .transport
            .call(self.call(method, params, timeout))
            .await?;
        decode(card, record)
    }

    fn call(&self, method: &'static str, params: Value, timeout: Duration) -> ConsentCall {
        ConsentCall::new(
            self.scope.clone(),
            self.project_root.clone(),
            self.session.clone(),
            method,
            params,
            timeout,
        )
    }
}

fn request(
    card: &Card,
    call_key: String,
    with_note: bool,
    with_always: bool,
) -> Result<CardRequest, ConsentError> {
    let fields = CardFields {
        call_key,
        command: card.command.clone(),
        cwd: path_field(&card.cwd),
        shell: path_field(&card.shell),
        escapes_level: card.level,
        background: card.background,
        reason: card.reason.clone(),
        expires_in_ms: EXPIRES_IN_MS,
        partly_read: None,
        always_programs: if with_always {
            card.always.clone()
        } else {
            None
        },
        command_note: if with_note {
            Some(command_note(card, with_always && card.always.is_some())?)
        } else {
            None
        },
    };
    fields.validate_for(true).map_err(malformed)?;
    Ok(CardRequest {
        kind: CardKind::SandboxEscape,
        require_presence: None,
        everyday: None,
        sandbox_escape: fields,
    })
}

fn command_note(card: &Card, offers_always: bool) -> Result<CommandNote, ConsentError> {
    let program = || {
        [(
            card.program.clone(),
            cortexkit_causes::Value::name(&card.program),
        )]
    };
    let mut clauses = vec![words::ONLY_THIS_PROGRAM_RUNS_OUTSIDE.fixed()];
    for (flag, wording) in [
        (Broad::AnyFolder, words::PROGRAM_DOOR_ANY_FOLDER),
        (Broad::WholeLogin, words::PROGRAM_DOOR_WHOLE_LOGIN),
        (
            Broad::RunsProjectCode,
            // The longer sentence names a choice that this card has to offer.
            if offers_always {
                words::PROGRAM_DOOR_PROJECT_CODE
            } else {
                words::PROGRAM_DOOR_PROJECT_FILES
            },
        ),
    ] {
        if card.broad.contains(&flag) {
            clauses.push(wording.text(program()));
        }
    }
    if card.pin_changed {
        clauses.push(words::PROGRAM_DOOR_PIN_CHANGED.text(program()));
    }
    let mut text = String::new();
    let mut parts = Vec::new();
    for clause in clauses {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&clause.english);
        parts.push(
            clause
                .words
                .ok_or_else(|| malformed("invalid door card phrase"))?,
        );
    }
    let words = if parts.len() == 1 {
        json!(&parts[0])
    } else {
        json!({"join": "sentences", "of": parts})
    };
    Ok(CommandNote { text, words })
}

fn decode(card: &FiledCard, record: Value) -> Result<Option<CardAnswer>, ConsentError> {
    if record.get("elicitation_id").and_then(Value::as_str) != Some(card.id.as_str()) {
        return Err(malformed("door card answer has a different elicitation_id"));
    }
    let record: RequesterRecord = serde_json::from_value(record)
        .map_err(|_| malformed("the door card record is not understood"))?;
    if record.sandbox_escape != card.fields {
        return Err(malformed("door card answer has different request fields"));
    }
    let invalid = || malformed("the door card answer is not understood");
    let answer = match record.state.as_str() {
        "pending" => return Ok(None),
        "expired" => CardAnswer::Negative(NegativeAnswer::Expired),
        "answered" if sandbox_escape::answered_by_person(&record.metadata) => {
            let flag = record.metadata.get("include_worktrees");
            match record.answered_choice_id.as_deref() {
                Some("decline") if flag.is_none() => CardAnswer::Negative(NegativeAnswer::Declined),
                Some("run_once") if flag.is_none() => CardAnswer::RunOnce {
                    elicitation_id: card.id.clone(),
                },
                Some("always_programs") => {
                    let offer = card.fields.always_programs.as_ref().ok_or_else(invalid)?;
                    let include_worktrees = match (offer.worktrees.is_some(), flag) {
                        (true, Some(flag)) => flag.as_bool().ok_or_else(invalid)?,
                        (false, None) => false,
                        _ => return Err(invalid()),
                    };
                    CardAnswer::Always {
                        elicitation_id: card.id.clone(),
                        include_worktrees,
                    }
                }
                _ => return Err(invalid()),
            }
        }
        _ => return Err(invalid()),
    };
    Ok(Some(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxMode;
    use crate::subc::ConsentFuture;
    use aft_engine::sandbox_spawn::sandbox_escape::AlwaysPrograms;
    use std::sync::Mutex;

    fn card() -> Card {
        Card {
            command: "AWS_PROFILE= AWS_REGION=(hidden) terraform $'plan\\nnow'".into(),
            cwd: "/example/project".into(),
            shell: "/bin/zsh".into(),
            level: SandboxMode::Strict,
            background: true,
            reason: String::new(),
            program: "terraform".into(),
            broad: &[Broad::WholeLogin, Broad::RunsProjectCode],
            pin_changed: true,
            always: None,
        }
    }

    #[test]
    fn program_door_card_note_joins_all_applicable_approved_phrases() {
        let mut card = card();
        // Without the choice "Always allow", the note doesn't speak of it.
        let plain = request(&card, "key".into(), true, false).unwrap();
        let note = plain.sandbox_escape.command_note.unwrap();
        assert!(note
            .text
            .contains("`terraform` runs files from this project. `terraform` has"));
        assert_eq!(
            note.words["of"][2]["code"],
            "program_door_runs_project_files"
        );
        card.always = Some(AlwaysPrograms {
            project_root: "/example/project".into(),
            programs: vec!["/usr/bin/terraform".into()],
            worktrees: None,
        });
        let request = request(&card, "key".into(), true, true).unwrap();
        let fields = request.sandbox_escape;
        let note = fields.command_note.as_ref().unwrap();
        assert_eq!(note.text, concat!(
            "Only this program runs outside the sandbox. The rest of the command stays inside. ",
            "`terraform` can change everything that your login can change. ",
            "`terraform` runs files from this project. With \"Always allow\", a Fonso can run anything outside the sandbox through it. ",
            "`terraform` has changed since you allowed it."
        ));
        assert_eq!(note.words["join"], "sentences");
        assert_eq!(
            note.words["of"][0],
            json!({"code": "only_this_program_runs_outside"})
        );
        for (index, (code, english)) in [
            ("program_door_can_change_whole_login", "`terraform` can change everything that your login can change."),
            ("program_door_runs_project_code", "`terraform` runs files from this project. With \"Always allow\", a Fonso can run anything outside the sandbox through it."),
            ("program_door_pin_changed", "`terraform` has changed since you allowed it."),
        ].into_iter().enumerate() {
            let phrase = &note.words["of"][index + 1];
            assert_eq!(phrase["code"], code);
            super::super::card_words::tests::check_text(&json!(english), phrase);
        }
        assert!(note.text.chars().count() < 500);
        assert_eq!(fields.reason, "");
        assert_eq!(fields.shell, "/bin/zsh");
        assert!(fields.background);
        assert!(fields.validate_for(true).is_ok());
        assert!(fields.validate().is_err());
        let mut with_partly_read = fields;
        with_partly_read.partly_read = Some(true);
        assert!(with_partly_read.validate_for(true).is_err());
    }

    struct Transport {
        note: bool,
        requests: Mutex<Vec<Value>>,
    }

    impl ConsentTransport for Transport {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            match call.method {
                "consent.request" => {
                    let mut requests = self.requests.lock().unwrap();
                    requests.push(call.params);
                    let id = format!("el_{}", requests.len());
                    Box::pin(async move { Ok(json!({"elicitation_id": id})) })
                }
                "consent.get" => {
                    let mut record = self.requests.lock().unwrap()[0].clone();
                    record["elicitation_id"] = json!("el_1");
                    record["state"] = json!("expired");
                    Box::pin(async move { Ok(record) })
                }
                _ => panic!("unexpected method {}", call.method),
            }
        }

        fn sandbox_escape_command_note(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
            let note = self.note;
            Box::pin(async move { note })
        }
    }

    #[tokio::test]
    async fn program_door_cards_use_fresh_keys_and_distinguish_expired_from_a_bad_read() {
        for with_note in [false, true] {
            let transport = Transport {
                note: with_note,
                requests: Mutex::default(),
            };
            let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": "program-door-card", "scope_epoch": 1, "kind": "head", "owner_authorized": true
            })).unwrap();
            let cards = DoorCards {
                transport: &transport,
                scope: ScopeSelector::new(stamp.owner, stamp.scope_ref, Some(stamp.scope_epoch)),
                project_root: "/example/project".into(),
                session: "program-door-card".into(),
            };
            let card = card();
            let first = cards.file(&card).await.unwrap();
            let second = cards.file(&card).await.unwrap();
            assert_ne!(first.fields.call_key, second.fields.call_key);
            assert_eq!(first.fields.reason, "");
            assert_eq!(first.fields.command_note.is_some(), with_note);
            assert!(matches!(
                cards.read(&first, None).await.unwrap(),
                Some(CardAnswer::Negative(NegativeAnswer::Expired))
            ));
            assert!(
                cards.read(&second, None).await.is_err(),
                "a result for a different card isn't an answer"
            );
        }
    }
}
