use super::{
    json, malformed, sandbox_escape, words, AuthorizationStamp, Card, CardAnswer, ConsentError,
    NegativeAnswer, Value,
};
use words::CardText;

pub(super) const EXPIRES: u64 = 600_000;

pub(super) fn request(
    card: &Card,
    fingerprint: bool,
    scope: &AuthorizationStamp,
) -> Result<Value, ConsentError> {
    let (_, computer) = aft_engine::local_secret::sudo::invoking_identity();
    params(card, fingerprint, &computer, scope)
}

fn params(
    card: &Card,
    fingerprint: bool,
    computer: &str,
    scope: &AuthorizationStamp,
) -> Result<Value, ConsentError> {
    let missing_words = || malformed("invalid sudo consent text");
    let title = words::SUDO_CONSENT_TITLE.names(&[computer]);
    let prompt = if fingerprint {
        words::SUDO_CONSENT_FINGERPRINT.fixed()
    } else {
        words::SUDO_CONSENT_ACCESS.fixed()
    };
    let mut facts = vec![
        (words::COMMAND.fixed(), CardText::as_written(&card.command)),
        (
            words::FOLDER.fixed(),
            CardText::as_written(&card.cwd.to_string_lossy()),
        ),
    ];
    if !card.reason.is_empty() {
        facts.push((words::PURPOSE.fixed(), CardText::as_written(&card.reason)));
    }
    let options = [
        ("allow_once", words::SUDO_CONSENT_RUN.fixed(), "grant"),
        ("deny", words::SUDO_CONSENT_DENY.fixed(), "decline"),
    ];
    let facts_words = facts.iter().map(|(label, value)| {
        Ok(json!({"label": label.words.as_ref().ok_or_else(missing_words)?, "value": value.words.as_ref().ok_or_else(missing_words)?}))
    }).collect::<Result<Vec<_>, ConsentError>>()?;
    let options_words = options
        .iter()
        .map(|(id, label, _)| {
            Ok((
                (*id).to_owned(),
                json!({"label": label.words.as_ref().ok_or_else(missing_words)?}),
            ))
        })
        .collect::<Result<serde_json::Map<String, Value>, ConsentError>>()?;
    Ok(json!({
        "kind": "consent", "title": title.english, "prompt": prompt.english,
        "facts": facts.iter().map(|(label, value)| json!({"label": label.english, "value": value.english})).collect::<Vec<_>>(),
        "options": options.iter().map(|(id, label, effect)| json!({"id": id, "label": label.english, "effect": effect})).collect::<Vec<_>>(),
        "default": "deny", "urgency": "normal", "on_expiry": "deny", "material_damage": true,
        "late_execution": "notify_only", "expires_in_ms": EXPIRES,
        "scope": scope,
        "target": {"kind": "computer", "label": computer},
        "words": {
            "title": title.words.ok_or_else(missing_words)?, "prompt": prompt.words.ok_or_else(missing_words)?,
            "target": {"label": CardText::as_written(computer).words.ok_or_else(missing_words)?},
            "facts": facts_words, "options": options_words,
        },
    }))
}

pub(super) fn decode(id: &str, record: &Value) -> Result<Option<CardAnswer>, ConsentError> {
    let invalid = || malformed("the sudo consent answer is not understood");
    if record["kind"] != "consent"
        || record["elicitation_id"].as_str() != Some(id)
        || record
            .get("round")
            .is_some_and(|round| round.as_u64() != Some(0))
    {
        return Err(invalid());
    }
    let answer = match record["state"].as_str() {
        Some("pending") => return Ok(None),
        Some("expired") => CardAnswer::Negative(NegativeAnswer::Expired),
        Some("answered")
            if record
                .as_object()
                .is_some_and(sandbox_escape::answered_by_person) =>
        {
            match record["answered_choice_id"].as_str() {
                Some("allow_once") => CardAnswer::SudoConsent,
                Some("deny") => CardAnswer::Negative(NegativeAnswer::Declined),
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

    #[test]
    fn program_door_sudo_consent_words_and_choices_are_the_same_at_every_level() {
        let stamp = serde_json::from_value::<subc_protocol::scope::ScopeStamp>(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "sudo-consent-folio", "scope_epoch": 1, "kind": "head", "owner_authorized": true
        }))
        .unwrap();
        let scope = AuthorizationStamp::from(&stamp);
        for level in [SandboxMode::Off, SandboxMode::Strict] {
            for fingerprint in [false, true] {
                let card = Card {
                    command: "sudo apt update".into(),
                    cwd: "/project".into(),
                    shell: "/bin/bash".into(),
                    reason: if fingerprint {
                        "Update packages".into()
                    } else {
                        String::new()
                    },
                    program: "sudo".into(),
                    level,
                    background: true,
                    broad: &[],
                    pin_changed: false,
                    always: None,
                    sudo_fingerprint: Some(fingerprint),
                };
                let params = params(&card, fingerprint, "studio", &scope).unwrap();
                assert_eq!(params["scope"], json!(scope));
                assert_eq!(params["kind"], "consent");
                assert_eq!(
                    params["title"],
                    "Run a command as the administrator on studio?"
                );
                assert_eq!(
                    params["prompt"],
                    if fingerprint {
                        "The command gets full access to the whole computer. After your yes, your Mac asks for your fingerprint or password there."
                    } else {
                        "The command gets full access to the whole computer."
                    }
                );
                assert_eq!(
                    params["facts"][0],
                    json!({"label": "Command", "value": "sudo apt update"})
                );
                assert_eq!(
                    params["facts"][1],
                    json!({"label": "Folder", "value": "/project"})
                );
                assert_eq!(
                    params["facts"].as_array().unwrap().len(),
                    if fingerprint { 3 } else { 2 }
                );
                assert_eq!(
                    params["options"],
                    json!([
                        {"id":"allow_once", "label":"Run once", "effect":"grant"},
                        {"id":"deny", "label":"Don't run", "effect":"decline"},
                    ])
                );
                assert_eq!(params["on_expiry"], "deny");
                assert_eq!(params["material_damage"], true);
                assert_eq!(params["words"]["facts"][0]["value"], "as_written");
                for field in ["title", "prompt"] {
                    words::tests::check_text(&params[field], &params["words"][field]);
                }
                for index in 0..2 {
                    let option = &params["options"][index];
                    let id = option["id"].as_str().unwrap();
                    words::tests::check_text(
                        &option["label"],
                        &params["words"]["options"][id]["label"],
                    );
                }
                for field in [
                    "require_presence",
                    "sandbox_escape",
                    "level",
                    "command_note",
                    "inputs",
                ] {
                    assert!(params.get(field).is_none(), "{field}");
                }
                crate::local_secret::approval::validate_filed_card(&params)
                    .expect("ordinary consent wire contract");
            }
        }
    }

    #[test]
    fn program_door_sudo_consent_only_accepts_the_persons_exact_answer() {
        let mut reply = json!({"kind":"consent", "state":"answered", "elicitation_id":"el_sudo", "answered_surface":"operator_app", "answered_choice_id":"allow_once"});
        assert!(matches!(
            decode("el_sudo", &reply),
            Ok(Some(CardAnswer::SudoConsent))
        ));
        assert!(decode("el_other", &reply).is_err());
        reply["answered_choice_id"] = json!("always_programs");
        assert!(decode("el_sudo", &reply).is_err());
        reply["answered_choice_id"] = json!("deny");
        assert!(matches!(
            decode("el_sudo", &reply),
            Ok(Some(CardAnswer::Negative(NegativeAnswer::Declined)))
        ));
        reply["state"] = json!("expired");
        assert!(matches!(
            decode("el_sudo", &reply),
            Ok(Some(CardAnswer::Negative(NegativeAnswer::Expired)))
        ));
    }
}
