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
    /// Kinds a `github.repo.get` call may select for its own digest: all of
    /// them except read kinds that exist only as a pre-read of a write and
    /// have no standalone read action.
    repo_get_kinds: Vec<Value>,
}

impl Vocabulary {
    fn load(bytes: &[u8]) -> Result<Self, String> {
        let document: Document =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        let allows_fallback = match document.kind.as_str() {
            "github-vocabulary/v1.1" => false,
            "github-vocabulary/v1.3"
            | "github-vocabulary/v1.4"
            | "github-vocabulary/v1.5"
            | "github-vocabulary/v1.6" => true,
            _ => return Err("unexpected GitHub vocabulary format".into()),
        };
        check_fallback(&document.kinds, allows_fallback)?;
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
                .map(|id| match kinds.get(id.as_str()) {
                    // A denied kind names what is never read, so no action can
                    // offer it.
                    Some(kind) if repo_get::is_denied(kind) => Err(format!(
                        "action {} contains the denied kind {id}",
                        action.id
                    )),
                    Some(kind) => Ok(*kind),
                    None => Err(format!("unknown kind {id}")),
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
        // Pre-read-only kinds (v1.6 collaborator permission and review comment
        // reads) have no action of their own. Keeping them out of `github.repo.get`
        // selection leaves such paths on their fallback action, so the digest
        // lookup never asks for an action that does not exist.
        let repo_get_kinds = document
            .kinds
            .iter()
            .filter(|kind| {
                kind["class"] != "read"
                    || kind.get("fallback") == Some(&Value::Bool(true))
                    || actions
                        .get(kind["kind"].as_str().unwrap_or(""))
                        .is_some_and(|action| action.effect == Effect::Read)
            })
            .cloned()
            .collect();
        Ok(Self {
            actions,
            kinds: document.kinds,
            repo_get_kinds,
        })
    }

    fn read_digest(&self, id: &str) -> Option<&str> {
        let action = self.actions.get(id)?;
        (action.effect == Effect::Read).then_some(action.definition_digest.as_str())
    }

    fn read_request_digest(&self, arguments: &Value) -> Result<Option<&str>, ()> {
        let id = arguments["action"].as_str().ok_or(())?;
        if self
            .kinds
            .iter()
            .any(|kind| kind["kind"] == id && repo_get::is_denied(kind))
        {
            return Err(());
        }
        if id != "github.repo.get" || arguments["args"]["path"] == "" {
            return Ok(self.read_digest(id));
        }
        let kind = repo_get::selected_kind(&self.repo_get_kinds, arguments).ok_or(())?;
        let action = self.actions.get(kind).ok_or(())?;
        if action.effect != Effect::Read || !action.definition.iter().any(|member| member == kind) {
            return Err(());
        }
        Ok(Some(action.definition_digest.as_str()))
    }

    fn write_digest(&self, request: &Value) -> Option<&str> {
        let action = self.actions.get(write_action::from_request(request)?)?;
        (action.effect != Effect::Read).then_some(action.definition_digest.as_str())
    }
}

/// A fallback kind admits reads that no other kind names, so a malformed one
/// invalidates the whole vocabulary instead of being ignored.
fn check_fallback(kinds: &[Value], allowed: bool) -> Result<(), String> {
    let mut found = false;
    for record in kinds {
        let Some(fallback) = record.get("fallback") else {
            continue;
        };
        let id = record["kind"].as_str().unwrap_or("without an ID");
        if !allowed {
            return Err(format!(
                "kind {id} has a fallback member, which this vocabulary format doesn't define"
            ));
        }
        if fallback != true {
            return Err(format!("fallback of kind {id} must be true"));
        }
        if record["class"] != "read" {
            return Err(format!("fallback kind {id} must have class read"));
        }
        let single_get = record["requests"]
            .as_array()
            .is_some_and(|requests| requests.len() == 1 && requests[0]["rest"]["method"] == "GET");
        if !single_get {
            return Err(format!("fallback kind {id} must have exactly one GET rule"));
        }
        if std::mem::replace(&mut found, true) {
            return Err(format!("kind {id} is a second fallback"));
        }
    }
    Ok(())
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

pub(crate) fn read_request_digest(arguments: &Value) -> Result<Option<&'static str>, ()> {
    loaded().ok_or(())?.read_request_digest(arguments)
}

/// Whether a denied kind covers this read. Such a read is refused here, whatever
/// Service Connections supports: an older one gets reads without a digest and
/// can't tell which kinds this vocabulary denies.
pub(crate) fn denies_read(arguments: &Value) -> bool {
    loaded().is_none_or(|vocabulary| repo_get::is_denied_read(&vocabulary.kinds, arguments))
}

pub(crate) fn write_digest(request: &Value) -> Option<&'static str> {
    loaded()?.write_digest(request)
}

#[cfg(test)]
mod fallback_tests;
#[cfg(test)]
mod tests;
