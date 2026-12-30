use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
// Declaration order is the application order; Head and Worker are exclusive.
pub(super) enum Condition {
    Head,
    Worker,
    SavedKeys,
    Remote,
    Revisions,
    Powershell,
}

impl Condition {
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Variant(u8);

impl std::fmt::Debug for Variant {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use Condition::*;
        out.debug_list()
            .entries(
                [Head, Worker, SavedKeys, Remote, Revisions, Powershell]
                    .into_iter()
                    .filter(|condition| self.has(*condition)),
            )
            .finish()
    }
}

impl Variant {
    pub(super) fn with(self, condition: Condition) -> Self {
        Self(self.0 | condition.bit())
    }

    pub(super) fn has(self, condition: Condition) -> bool {
        self.0 & condition.bit() != 0
    }

    #[cfg(test)]
    pub(super) fn key(self) -> u8 {
        self.0
    }

    fn valid(self) -> bool {
        use Condition::*;
        !(self.has(Head) && self.has(Worker))
            && (!self.has(Powershell) || self.0 == Powershell.bit())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    schema: Map<String, Value>,
    parts: Vec<Part>,
    overlays: Vec<Overlay>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Overlay {
    condition: Condition,
    #[serde(default)]
    arguments: Arguments,
    #[serde(default)]
    parts: Vec<PartEdit>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Arguments {
    add: Map<String, Value>,
    remove: Vec<String>,
    text: BTreeMap<String, String>,
    optional: Vec<String>,
    require: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum PartEdit {
    Splice {
        at: isize,
        #[serde(default)]
        remove: usize,
        #[serde(default)]
        insert: Vec<Part>,
    },
    ReplaceAll {
        parts: Vec<Part>,
    },
}

// Match the JSON consumed by the catalog renderer, but reject misspelled or
// misplaced fields before the renderer receives it.
#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Part {
    Text(String),
    Tool {
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        article: Option<bool>,
    },
    Needs {
        needs: Vec<String>,
        parts: Vec<Part>,
        #[serde(rename = "else", default, skip_serializing_if = "Option::is_none")]
        otherwise: Option<Vec<Part>>,
    },
    Capability {
        needs_capability: Capability,
        parts: Vec<Part>,
        #[serde(rename = "else", default, skip_serializing_if = "Option::is_none")]
        otherwise: Option<Vec<Part>>,
    },
    Join {
        join: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        items: Vec<Vec<Part>>,
    },
}

#[derive(Clone, Deserialize, serde::Serialize)]
enum Capability {
    #[serde(rename = "awaited-work/v1")]
    AwaitedWork,
}

pub(super) struct Composed {
    pub(super) schema: Value,
    pub(super) parts: Value,
}

pub(super) struct Variants<T> {
    conditions: Variant,
    pub(super) entries: BTreeMap<Variant, T>,
}

impl<T> Variants<T> {
    pub(super) fn has(&self, condition: Condition) -> bool {
        self.conditions.has(condition)
    }

    pub(super) fn get(&self, requested: Variant) -> Option<&T> {
        self.entries.get(&Variant(requested.0 & self.conditions.0))
    }

    pub(super) fn map<U>(self, mut f: impl FnMut(Variant, T) -> U) -> Variants<U> {
        Variants {
            conditions: self.conditions,
            entries: self
                .entries
                .into_iter()
                .map(|(variant, entry)| (variant, f(variant, entry)))
                .collect(),
        }
    }
}

impl Definition {
    pub(super) fn load(source: &str) -> Result<Variants<Composed>, String> {
        let definition: Self = serde_json::from_str(source).map_err(|error| error.to_string())?;
        definition.variants()
    }

    fn variants(mut self) -> Result<Variants<Composed>, String> {
        self.overlays.sort_by_key(|overlay| overlay.condition);
        let mut conditions = Variant::default();
        let mut variants = vec![conditions];
        for overlay in &self.overlays {
            let condition = overlay.condition;
            if conditions.has(condition) {
                return Err(format!("duplicate {condition:?} overlay"));
            }
            conditions = conditions.with(condition);
            let added: Vec<_> = variants
                .iter()
                .map(|variant| variant.with(condition))
                .filter(|variant| variant.valid())
                .collect();
            variants.extend(added);
        }
        let entries = variants
            .into_iter()
            .map(|variant| {
                self.compose(variant)
                    .map(|entry| (variant, entry))
                    .map_err(|error| format!("{variant:?}: {error}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Variants {
            conditions,
            entries,
        })
    }

    fn compose(&self, variant: Variant) -> Result<Composed, String> {
        let mut schema = self.schema.clone();
        let mut parts = self.parts.clone();
        for overlay in &self.overlays {
            if variant.has(overlay.condition) {
                overlay
                    .apply(&mut schema, &mut parts)
                    .map_err(|error| format!("{:?} overlay: {error}", overlay.condition))?;
            }
        }
        validate::schema(&schema)?;
        if parts.is_empty() {
            return Err("description parts are empty".into());
        }
        Ok(Composed {
            schema: Value::Object(schema),
            parts: serde_json::to_value(parts).map_err(|error| error.to_string())?,
        })
    }
}

impl Overlay {
    fn apply(&self, schema: &mut Map<String, Value>, parts: &mut Vec<Part>) -> Result<(), String> {
        self.arguments.apply(schema)?;
        for edit in &self.parts {
            match edit {
                PartEdit::ReplaceAll { parts: replacement } => parts.clone_from(replacement),
                PartEdit::Splice { at, remove, insert } => {
                    let start = if *at < 0 {
                        parts.len().checked_add_signed(*at)
                    } else {
                        Some(at.unsigned_abs())
                    };
                    let range = start.and_then(|start| {
                        let end = start.checked_add(*remove)?;
                        (end <= parts.len()).then_some(start..end)
                    });
                    parts.splice(
                        range.ok_or_else(|| {
                            format!("part splice at {at}, removing {remove}, is out of bounds")
                        })?,
                        insert.iter().cloned(),
                    );
                }
            }
        }
        Ok(())
    }
}

impl Arguments {
    fn apply(&self, schema: &mut Map<String, Value>) -> Result<(), String> {
        let properties = schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .ok_or("schema.properties must be an object")?;
        for name in &self.remove {
            if !properties.contains_key(name) {
                return Err(format!("cannot remove absent argument `{name}`"));
            }
        }
        // Retaining rather than removing by key preserves wire order even if
        // a consumer enables serde_json's preserve_order feature.
        properties.retain(|name, _| !self.remove.contains(name));
        for (name, value) in &self.add {
            if properties.insert(name.clone(), value.clone()).is_some() {
                return Err(format!("cannot add existing argument `{name}`"));
            }
        }
        for (name, text) in &self.text {
            let property = properties
                .get_mut(name)
                .and_then(Value::as_object_mut)
                .ok_or_else(|| format!("cannot change text of absent argument `{name}`"))?;
            property.insert("description".into(), Value::String(text.clone()));
        }
        if !self.require.is_empty() {
            schema
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()));
        }
        if let Some(required) = schema.get_mut("required") {
            let required = required
                .as_array_mut()
                .ok_or("schema.required must be a list")?;
            required.retain(|name| !self.remove.iter().any(|removed| name == removed.as_str()));
            for name in &self.optional {
                let index = required
                    .iter()
                    .position(|field| field == name.as_str())
                    .ok_or_else(|| format!("cannot make `{name}` optional: it is not required"))?;
                required.remove(index);
            }
            required.extend(self.require.iter().cloned().map(Value::String));
        } else if !self.optional.is_empty() {
            return Err("cannot make arguments optional: schema has no required arguments".into());
        }
        Ok(())
    }
}

#[path = "validate.rs"]
mod validate;
