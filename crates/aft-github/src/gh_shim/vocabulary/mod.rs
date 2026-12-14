use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::OnceLock;

mod repo_get;
mod write_action;

const BYTES: &[u8] = include_bytes!("github-vocabulary.json");

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Send,
    Change,
    Read,
}

#[derive(Deserialize)]
struct Action {
    id: String,
    definition: Vec<String>,
    definition_digest: String,
    effect: Effect,
}

#[derive(Deserialize)]
struct Document {
    kind: String,
    matcher_version: String,
    kinds: Vec<Value>,
    actions: Vec<Action>,
}

#[derive(Serialize)]
struct Definition<'a> {
    definition: Vec<&'a Value>,
    matcher_version: &'a str,
}

struct Vocabulary {
    actions: BTreeMap<String, Action>,
    kinds: Vec<Value>,
}

impl Vocabulary {
    fn load(bytes: &[u8]) -> Result<Self, String> {
        let document: Document =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if document.kind != "github-vocabulary/v1.1" {
            return Err("unexpected GitHub vocabulary format".into());
        }
        let mut kinds = BTreeMap::new();
        for record in &document.kinds {
            let id = record["kind"].as_str().ok_or("kind record lacks an ID")?;
            if kinds.insert(id, record).is_some() {
                return Err(format!("duplicate kind {id}"));
            }
        }
        let mut actions = BTreeMap::new();
        for action in document.actions {
            // Hash complete kind records in definition order, not the action ID,
            // effect, or label. Different actions can have the same definition.
            let definition = action
                .definition
                .iter()
                .map(|id| {
                    kinds
                        .get(id.as_str())
                        .copied()
                        .ok_or_else(|| format!("unknown kind {id}"))
                })
                .collect::<Result<_, _>>()?;
            let canonical = serde_jcs::to_vec(&Definition {
                definition,
                matcher_version: &document.matcher_version,
            })
            .map_err(|error| error.to_string())?;
            if format!("{:x}", Sha256::digest(canonical)) != action.definition_digest {
                return Err(format!("definition digest differs for {}", action.id));
            }
            if actions.insert(action.id.clone(), action).is_some() {
                return Err("duplicate action ID".into());
            }
        }
        Ok(Self {
            actions,
            kinds: document.kinds,
        })
    }
}

fn loaded() -> Option<&'static Vocabulary> {
    static VOCABULARY: OnceLock<Result<Vocabulary, String>> = OnceLock::new();
    VOCABULARY
        .get_or_init(|| {
            Vocabulary::load(BYTES).inspect_err(|error| {
                crate::slog_warn!("gh_shim: embedded GitHub vocabulary is invalid: {error}");
            })
        })
        .as_ref()
        .ok()
}

pub(crate) fn available() -> bool {
    loaded().is_some()
}

pub(crate) fn read_digest(id: &str) -> Option<&'static str> {
    let action = loaded()?.actions.get(id)?;
    (action.effect == Effect::Read).then_some(action.definition_digest.as_str())
}

pub(crate) fn read_request_digest(arguments: &Value) -> Result<Option<&'static str>, ()> {
    let id = arguments["action"].as_str().ok_or(())?;
    if id != "github.repo.get" || arguments["args"]["path"] == "" {
        return Ok(read_digest(id));
    }
    let vocabulary = loaded().ok_or(())?;
    let kind = repo_get::selected_kind(&vocabulary.kinds, arguments).ok_or(())?;
    let action = vocabulary.actions.get(kind).ok_or(())?;
    if action.effect != Effect::Read || !action.definition.iter().any(|member| member == kind) {
        return Err(());
    }
    Ok(Some(action.definition_digest.as_str()))
}

pub(crate) fn write_digest(request: &Value) -> Option<&'static str> {
    let action = loaded()?
        .actions
        .get(write_action::from_request(request)?)?;
    (action.effect != Effect::Read).then_some(action.definition_digest.as_str())
}

#[cfg(test)]
mod tests;
