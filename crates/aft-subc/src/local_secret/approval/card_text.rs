use super::{
    codec_error, statement, validate_card_text, AuthorizationStamp, Card, Context, GitOperation,
    Refusal, Result, SealedText, Undoable,
};
use crate::subc::card_words::{self as words, CardText};
use serde_json::{json, Map, Value};
use std::borrow::Cow;

pub(super) fn sudo_label(user: &str, computer: &str) -> CardText {
    words::SUDO_PASSWORD.names(&[user, computer])
}

pub(super) fn passphrase_label(file: &str) -> CardText {
    words::SSH_PASSPHRASE.names(&[&display_key_file(file)])
}

fn display_key_file(file: &str) -> Cow<'_, str> {
    // The card should look like a local Windows path without changing the
    // spelling ssh gave the key lookup.
    if cfg!(windows) && std::path::Path::new(file).is_absolute() && file.contains('/') {
        Cow::Owned(file.replace('/', "\\"))
    } else {
        Cow::Borrowed(file)
    }
}

fn fact(label: CardText, value: CardText) -> [CardText; 2] {
    [label, value]
}

pub(super) fn encode_card(
    context: &Context,
    card: Card<'_>,
    key: Option<&SealedText>,
) -> Result<Value> {
    validate_card_text(context, card)?;
    let command = statement::quote_argv(&context.argv)?;
    if command.len() > 2048 {
        return Err(Refusal::SecretCommandTooLong);
    }
    let door = match card {
        Card::Sudo(request) => request.door_display.as_ref(),
        _ => None,
    };
    let mut facts = vec![
        fact(
            words::COMMAND.fixed(),
            CardText::as_written(door.map_or(command.as_str(), |display| &display.command)),
        ),
        fact(
            words::FOLDER.fixed(),
            CardText::as_written(&context.workdir),
        ),
    ];
    let purpose = door.map_or(Some(context.purpose.as_str()), |display| {
        display.description.as_deref()
    });
    if let Some(purpose) = purpose
        .filter(|purpose| !purpose.is_empty() && matches!(card, Card::Sudo(_) | Card::Git(_)))
    {
        facts.push(fact(words::PURPOSE.fixed(), CardText::as_written(purpose)));
    }
    let (title, prompt, target_kind, target_label, material_damage) = match card {
        Card::Sudo(request) => {
            let undoable = match request.undoable {
                Undoable::Yes => words::UNDOABLE_YES,
                Undoable::No => words::UNDOABLE_NO,
                Undoable::Unknown => words::UNDOABLE_UNKNOWN,
            };
            if door.is_none() {
                facts.push(fact(
                    words::EXPECTS.fixed(),
                    CardText::as_written(&request.expects),
                ));
                facts.push(fact(words::UNDOABLE.fixed(), undoable.fixed()));
            }
            (
                words::SUDO_TITLE.names(&[&request.computer]),
                words::SUDO_PROMPT.fixed(),
                "computer",
                request.computer.clone(),
                true,
            )
        }
        Card::Ssh(target) => {
            facts.insert(
                0,
                fact(
                    words::SSH_ALLOWS.fixed(),
                    words::SSH_SHELL.names(&[&target.host, &target.user]),
                ),
            );
            (
                words::SSH_TITLE.fixed(),
                words::SSH_PROMPT.names(&[&target.user, &target.host]),
                "ssh",
                format!("{}@{}", target.user, target.host),
                false,
            )
        }
        Card::Passphrase(request) => (
            words::SSH_PASSPHRASE_TITLE.names(&[
                &display_key_file(&request.file),
                &request.target.user,
                &request.target.host,
            ]),
            words::SSH_PASSPHRASE_PROMPT.names(&[&request.target.host, &request.target.user]),
            "ssh",
            format!("{}@{}", request.target.user, request.target.host),
            false,
        ),
        Card::Git(request) => {
            let (title, prompt) = match request.operation {
                GitOperation::Push => (words::GIT_PUSH_TITLE, words::GIT_PUSH_PROMPT),
                GitOperation::Fetch => (words::GIT_FETCH_TITLE, words::GIT_FETCH_PROMPT),
            };
            let repository = format!("{}/{}", request.target.host, request.target.path);
            facts.insert(
                0,
                fact(
                    words::GIT_HOW.fixed(),
                    words::GIT_TOKEN.names(&[&request.target.host]),
                ),
            );
            (
                title.fixed(),
                prompt.names(&[&repository]),
                "git",
                repository,
                false,
            )
        }
    };
    let mut options = if key.is_some() {
        vec![("send", words::SEND.fixed(), "grant")]
    } else {
        vec![
            ("once", words::ONCE.fixed(), "grant"),
            ("hour", words::HOUR.fixed(), "grant"),
            ("session", words::SESSION.fixed(), "grant"),
        ]
    };
    options.push(("decline", words::DECLINE.fixed(), "decline"));
    let target = CardText::as_written(&target_label);

    let params = json!({
        "kind":"consent", "title":title.english, "prompt":prompt.english,
        "facts":facts.iter().map(|[label, value]| json!({"label":label.english,"value":value.english})).collect::<Vec<_>>(),
        "options":options.iter().map(|(id, label, effect)| json!({"id":id,"label":label.english,"effect":effect})).collect::<Vec<_>>(),
        "default":"decline", "urgency":"normal", "on_expiry":"deny", "material_damage":material_damage,
        "late_execution":"notify_only", "target":{"kind":target_kind,"label":target.english}, "expires_in_ms":600_000,
        "scope":AuthorizationStamp::from(&context.stamp),
    });
    let mut params = if let Some(key) = key {
        super::super::sealed_text::request_params(params, key).map_err(codec_error)?
    } else {
        params
    };
    if let Some(words) = descriptions(&title, &prompt, &target, &facts, &options, card, key) {
        params["words"] = words;
    }
    Ok(params)
}

fn member(fields: &mut Map<String, Value>, field: &str, text: &CardText) -> Option<()> {
    if !text.english.is_empty() {
        fields.insert(field.into(), json!(text.words.as_ref()?));
    }
    Some(())
}

fn descriptions(
    title: &CardText,
    prompt: &CardText,
    target: &CardText,
    facts: &[[CardText; 2]],
    options: &[(&str, CardText, &str)],
    card: Card<'_>,
    key: Option<&SealedText>,
) -> Option<Value> {
    let mut words = Map::new();
    member(&mut words, "title", title)?;
    member(&mut words, "prompt", prompt)?;
    let mut labels = Map::new();
    member(&mut labels, "label", target)?;
    if !labels.is_empty() {
        words.insert("target".into(), labels.into());
    }
    let facts = facts
        .iter()
        .map(|[label, value]| {
            let mut fields = Map::new();
            member(&mut fields, "label", label)?;
            member(&mut fields, "value", value)?;
            Some(Value::Object(fields))
        })
        .collect::<Option<Vec<_>>>()?;
    words.insert("facts".into(), facts.into());
    let mut choices = Map::new();
    for (id, label, _) in options {
        choices.insert((*id).into(), json!({"label":label.words.as_ref()?}));
    }
    words.insert("options".into(), choices.into());

    if let Some(key) = key {
        let (id, label) = match card {
            Card::Sudo(request) => (
                "password",
                sudo_label(&request.invoking_user, &request.computer),
            ),
            Card::Passphrase(request) => ("passphrase", passphrase_label(&request.file)),
            _ => return None,
        };
        let input = key.input();
        if input["id"] != id || input["label"] != label.english {
            return None;
        }
        words.insert("inputs".into(), json!({id: {"label":label.words?}}));
    }
    Some(Value::Object(words))
}
