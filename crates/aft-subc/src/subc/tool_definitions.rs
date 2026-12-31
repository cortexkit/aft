//! Native argument schemas and description parts, composed once per variant.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{json, Value};

use super::tool_provider::description_parts;

mod model;
mod sources;
use model::{Condition, Definition, Variant, Variants};

struct Entry {
    schema: Value,
    parts: Value,
    flat: String,
}

static DEFINITIONS: LazyLock<BTreeMap<&str, Variants<Entry>>> = LazyLock::new(|| {
    sources::SOURCES
        .iter()
        .filter_map(|&(name, source)| {
            // The unit tests validate these exact inputs, including every
            // overlay combination. Do not panic while starting the daemon.
            match Definition::load(source) {
                Ok(variants) => Some((
                    name,
                    variants.map(|variant, entry| Entry {
                        flat: description_parts::render_flat(
                            &entry.parts,
                            name == "bash" && !variant.has(Condition::Powershell),
                        ),
                        schema: entry.schema,
                        parts: entry.parts,
                    }),
                )),
                Err(error) => {
                    tracing::error!(tool = %name, %error, "a tool definition could not be loaded");
                    None
                }
            }
        })
        .collect()
});

fn stock(name: &str) -> Option<&'static Variants<Entry>> {
    DEFINITIONS.get(if name == "powershell" { "bash" } else { name })
}

fn entry(name: &str, variant: Variant) -> Option<&'static Entry> {
    let variant = if name == "powershell" {
        Variant::default().with(Condition::Powershell)
    } else {
        variant
    };
    stock(name)?.get(variant)
}

fn preset_variant(preset: &str) -> Variant {
    let variant = Variant::default();
    match preset {
        "head" => variant.with(Condition::Head),
        "worker" => variant.with(Condition::Worker),
        _ => variant,
    }
}

fn override_pair(entry: &Entry) -> (Value, Option<String>) {
    let mut schema = entry.schema.clone();
    // The catalog entry builder removes the root description after taking the
    // text. Keep this helper's schema shape for existing callers.
    schema["description"] = Value::String(entry.flat.clone());
    (schema, Some(entry.flat.clone()))
}

pub(super) fn catalog_tool_schema(name: &str) -> Value {
    base_entry(name)
        .map(|entry| entry.schema.clone())
        .unwrap_or_else(|| {
            log::warn!("subc build_manifest: missing schema for tool {name:?}; using placeholder");
            json!({ "type": "object" })
        })
}

pub(super) fn tool_description(name: &str) -> Option<String> {
    Some(base_entry(name)?.flat.clone())
}

fn base_entry(name: &str) -> Option<&'static Entry> {
    (name != "bash_watch").then_some(())?;
    entry(name, Variant::default())
}

pub(super) fn remote_tool(preset: Option<&str>, name: &str) -> Option<(Value, Option<String>)> {
    shell_variant(preset.unwrap_or("head"), name, true, false).map(override_pair)
}

pub(super) fn local_secret_tool(
    preset: Option<&str>,
    name: &str,
    remote_runs: bool,
) -> Option<(Value, Option<String>)> {
    shell_variant(preset.unwrap_or("head"), name, remote_runs, true).map(override_pair)
}

fn shell_variant(
    preset: &str,
    name: &str,
    remote: bool,
    saved_keys: bool,
) -> Option<&'static Entry> {
    let definition = stock(name)?;
    let gate = if saved_keys {
        Condition::SavedKeys
    } else {
        Condition::Remote
    };
    if name == "powershell" || !matches!(preset, "head" | "worker") || !definition.has(gate) {
        return None;
    }
    let variant = catalog_variant(preset, remote, false, saved_keys);
    entry(name, variant)
}

pub(super) fn revision_tool(name: &str) -> Option<(Value, Option<String>)> {
    stock(name)?.has(Condition::Revisions).then_some(())?;
    entry(name, Variant::default().with(Condition::Revisions)).map(override_pair)
}

pub(super) fn preset_tool(preset: &str, name: &str) -> Option<(Value, Option<String>)> {
    let condition = match preset {
        "head" => Condition::Head,
        "worker" => Condition::Worker,
        _ => return None,
    };
    let definition = stock(name)?;
    // The worker has the base watch and PowerShell entries, not alternate text.
    if !definition.has(condition)
        && !(condition == Condition::Worker && matches!(name, "bash_watch" | "powershell"))
    {
        return None;
    }
    entry(name, Variant::default().with(condition)).map(override_pair)
}

fn catalog_variant(preset: &str, remote: bool, revisions: bool, saved_keys: bool) -> Variant {
    let mut variant = preset_variant(preset);
    if matches!(preset, "head" | "worker") {
        if remote {
            variant = variant.with(Condition::Remote);
        }
        if saved_keys {
            variant = variant.with(Condition::SavedKeys);
        }
    }
    if revisions {
        variant = variant.with(Condition::Revisions);
    }
    variant
}

pub(super) fn catalog_description_parts(
    name: &str,
    preset: &str,
    remote: bool,
    revisions: bool,
    saved_keys: bool,
) -> Option<&'static Value> {
    if name == "bash_watch" && !matches!(preset, "head" | "worker") {
        return None;
    }
    let variant = catalog_variant(preset, remote, revisions, saved_keys);
    Some(&entry(name, variant)?.parts)
}

#[cfg(any(test, feature = "test-hooks"))]
pub(super) fn base_names() -> impl Iterator<Item = &'static str> {
    DEFINITIONS
        .keys()
        .copied()
        .filter(|&name| name != "bash_watch")
        .chain(std::iter::once("powershell"))
}

#[cfg(test)]
pub(super) fn definition_fingerprints(name: &str) -> (String, String) {
    use sha2::{Digest, Sha256};

    fn hash(input: impl serde::Serialize) -> String {
        let mut canonical = serde_json::to_value(input).unwrap();
        canonical.sort_all_objects();
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&canonical).unwrap())
        )
    }

    fn argument_text<'a>(
        schema: &'a Value,
        path: &str,
        descriptions: &mut BTreeMap<String, &'a str>,
    ) {
        if let Some(text) = schema["description"].as_str() {
            descriptions.insert(path.to_owned(), text);
        }
        if let Some(properties) = schema["properties"].as_object() {
            for (name, property) in properties {
                argument_text(property, &format!("{path}/properties/{name}"), descriptions);
            }
        }
        for key in ["items", "additionalProperties"] {
            if let Some(child) = schema.get(key) {
                argument_text(child, &format!("{path}/{key}"), descriptions);
            }
        }
        for key in ["anyOf", "allOf", "oneOf", "prefixItems"] {
            if let Some(arms) = schema[key].as_array() {
                for (index, arm) in arms.iter().enumerate() {
                    argument_text(arm, &format!("{path}/{key}/{index}"), descriptions);
                }
            }
        }
    }

    let mut schemas = Vec::new();
    let mut text = Vec::new();
    for (variant, entry) in &stock(name)
        .expect("versioned tool has a definition")
        .entries
    {
        if variant.has(Condition::Powershell) != (name == "powershell") {
            continue;
        }
        let digest = cortexkit_role_tool_provider::catalog::schema_digest(&entry.schema).unwrap();
        schemas.push((variant.key(), digest.to_string()));
        let mut descriptions = BTreeMap::new();
        argument_text(&entry.schema, "", &mut descriptions);
        text.push((variant.key(), &entry.flat, &entry.parts, descriptions));
    }
    assert!(!schemas.is_empty(), "{name} has no definition variants");
    (hash(schemas), hash(text))
}

#[cfg(test)]
mod tests;
