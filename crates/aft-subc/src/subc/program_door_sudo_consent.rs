use super::{
    json, malformed, sandbox_escape, words, Card, CardAnswer, ConsentError, NegativeAnswer, Value,
};
use words::CardText;

pub(super) const EXPIRES: u64 = 600_000;

pub(super) fn request(card: &Card, fingerprint: bool) -> Result<Value, ConsentError> {
    let (_, computer) = aft_engine::local_secret::sudo::invoking_identity();
    params(card, fingerprint, &computer)
}

fn params(card: &Card, fingerprint: bool, computer: &str) -> Result<Value, ConsentError> {
    let missing_words = || malformed("invalid sudo consent text");
    let title = words::SUDO_CONSENT_TITLE.names(&[computer]);
    let access = words::SUDO_CONSENT_ACCESS.fixed();
    let explanation = words::SUDO_CONSENT_FINGERPRINT.fixed();
    let (prompt, prompt_words) = if fingerprint {
        (
            format!("{} {}", access.english, explanation.english),
            json!({
                "join": "sentences", "of": [access.words.ok_or_else(missing_words)?, explanation.words.ok_or_else(missing_words)?]
            }),
        )
    } else {
        (
            access.english,
            json!(access.words.ok_or_else(missing_words)?),
        )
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
        "kind": "consent", "title": title.english, "prompt": prompt,
        "facts": facts.iter().map(|(label, value)| json!({"label": label.english, "value": value.english})).collect::<Vec<_>>(),
        "options": options.iter().map(|(id, label, effect)| json!({"id": id, "label": label.english, "effect": effect})).collect::<Vec<_>>(),
        "default": "deny", "urgency": "normal", "on_expiry": "deny", "material_damage": true,
        "late_execution": "notify_only", "expires_in_ms": EXPIRES,
        "target": {"kind": "computer", "label": computer},
        "words": {
            "title": title.words.ok_or_else(missing_words)?, "prompt": prompt_words,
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
