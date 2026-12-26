//! User-owned benchmark inputs, separate from the schemas used to admit calls.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use cortexkit_role_tool_provider::{catalog::CapabilityGuide, OVERRIDE_INVALID, UNKNOWN_OVERRIDE};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::ErrorBody;

use super::catalog_guides::{self, MAX_GUIDE_BYTES};
use super::{guidance, legacy_head_tool_alias, versions, CatalogPreset, CatalogTool, HeadSettings};
use crate::config_live::ConfigFileWatch;

#[cfg(test)]
pub(in crate::subc) mod tests;

pub(in crate::subc) const PARAM: &str = "text_override";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Text {
    v: u32,
    #[serde(default, deserialize_with = "unique_map")]
    tools: BTreeMap<String, ToolText>,
    #[serde(default, deserialize_with = "unique_map")]
    pub(super) system_text: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "unique_map")]
    guides: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolText {
    #[serde(default, deserialize_with = "string_if_present")]
    description: Option<String>,
    #[serde(default, deserialize_with = "unique_map")]
    parameters: BTreeMap<String, Option<String>>,
    #[serde(default)]
    hidden: bool,
}

fn string_if_present<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    String::deserialize(de).map(Some)
}

fn unique_map<'de, D, V>(de: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct UniqueMap<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for UniqueMap<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("an object with unique keys")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut fields = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, V>()? {
                if fields.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                }
                fields.insert(key, value);
            }
            Ok(fields)
        }
    }
    de.deserialize_map(UniqueMap(std::marker::PhantomData))
}

#[derive(Default)]
struct ParameterPaths {
    known: BTreeSet<String>,
    required: BTreeSet<String>,
}

/// Union of current and legacy override keys and their schema variants.
static PARAMETER_PATHS: LazyLock<BTreeMap<String, ParameterPaths>> = LazyLock::new(|| {
    let mut paths = BTreeMap::new();
    for tool in versions::current_pin_tools() {
        for name in std::iter::once(tool.name.as_str()).chain(legacy_head_tool_alias(&tool.name)) {
            collect_paths(
                &tool.input_schema,
                "",
                paths.entry(name.to_owned()).or_default(),
            );
        }
    }
    paths
});

fn property_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}.{name}")
    }
}

fn collect_paths(schema: &Value, parent: &str, paths: &mut ParameterPaths) {
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        paths.required.extend(
            required
                .iter()
                .filter_map(Value::as_str)
                .map(|name| property_path(parent, name)),
        );
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, child) in properties {
            let path = property_path(parent, name);
            paths.known.insert(path.clone());
            collect_paths(child, &path, paths);
        }
    }
    if let Some(child) = schema.get("items").filter(|child| child.is_object()) {
        let path = format!("{parent}[]");
        paths.known.insert(path.clone());
        collect_paths(child, &path, paths);
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
            for branch in branches {
                collect_paths(branch, parent, paths);
            }
        }
    }
}

impl Text {
    fn validate(&self) -> Result<(), String> {
        if self.v != 1 {
            return Err(format!(
                "unsupported override version {} (expected 1)",
                self.v
            ));
        }
        for (name, tool) in &self.tools {
            let paths = PARAMETER_PATHS
                .get(name)
                .ok_or_else(|| format!("unknown tool {name:?}"))?;
            for (path, replacement) in &tool.parameters {
                if !paths.known.contains(path) {
                    return Err(format!("unknown parameter {path:?} for tool {name:?}"));
                }
                if replacement.is_none() && paths.required.contains(path) {
                    return Err(format!(
                        "cannot hide required parameter {path:?} for tool {name:?}"
                    ));
                }
            }
        }
        for id in self.system_text.keys() {
            if !guidance::SECTIONS.contains(&id.as_str()) {
                return Err(format!("unknown system-text section {id:?}"));
            }
        }
        for (id, guide) in &self.guides {
            if !catalog_guides::known_id(id) {
                return Err(format!("unknown capability guide {id:?}"));
            }
            validate_guide_length(id, guide)?;
        }
        Ok(())
    }

    fn tool(&self, name: &str, alias: Option<&str>) -> Option<&ToolText> {
        self.tools
            .get(name)
            .or_else(|| alias.and_then(|alias| self.tools.get(alias)))
    }

    pub(super) fn hide_tools(
        &self,
        tools: &mut Vec<CatalogTool>,
        legacy_name: impl Fn(&str) -> Option<&'static str>,
    ) -> bool {
        let hidden = |name: &str| {
            self.tool(name, legacy_name(name))
                .is_some_and(|tool| tool.hidden)
        };
        let before = tools.len();
        tools.retain(|tool| !hidden(&tool.name) && (tool.name != "bash_watch" || !hidden("bash")));
        tools.len() != before
    }

    pub(super) fn replace_tool_text(
        &self,
        tools: &mut [CatalogTool],
        references: &mut OverrideReferences<'_>,
        legacy_name: impl Fn(&str) -> Option<&'static str>,
    ) {
        for tool in tools {
            if let Some(replacement) = self.tool(&tool.name, legacy_name(&tool.name)) {
                if let Some(description) = &replacement.description {
                    references.observe(description);
                    tool.description = Some(description.clone());
                }
                // Edit only the served schema. Keep schema_digest and the call
                // pins based on it tied to the original admission schema.
                apply_parameter_overrides(
                    &mut tool.input_schema,
                    "",
                    &replacement.parameters,
                    references,
                );
            }
        }
    }
}

fn validate_guide_length(id: &str, guide: &str) -> Result<(), String> {
    let bytes = guide.len();
    if !(1..=MAX_GUIDE_BYTES).contains(&bytes) {
        return Err(format!(
            "capability guide {id:?} must contain 1–{MAX_GUIDE_BYTES} bytes (got {bytes})"
        ));
    }
    Ok(())
}

fn apply_parameter_overrides(
    schema: &mut Value,
    path: &str,
    replacements: &BTreeMap<String, Option<String>>,
    references: &mut OverrideReferences<'_>,
) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    if let Some(Some(replacement)) = replacements.get(path) {
        references.observe(replacement);
        node.insert("description".into(), json!(replacement));
    }
    let hides = |path: &str| replacements.get(path).is_some_and(Option::is_none);
    let mut removed = Vec::new();
    if let Some(properties) = node.get_mut("properties").and_then(Value::as_object_mut) {
        properties.retain(|name, child| {
            let child_path = property_path(path, name);
            if hides(child_path.as_str()) {
                removed.push(name.clone());
                false
            } else {
                apply_parameter_overrides(child, &child_path, replacements, references);
                true
            }
        });
    }
    if let Some(required) = node.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| {
            !name
                .as_str()
                .is_some_and(|name| removed.iter().any(|key| key == name))
        });
    }
    if let Some(child) = node.get_mut("items").filter(|child| child.is_object()) {
        let child_path = format!("{path}[]");
        if hides(child_path.as_str()) {
            node.remove("items");
        } else {
            apply_parameter_overrides(child, &child_path, replacements, references);
        }
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = node.get_mut(keyword).and_then(Value::as_array_mut) {
            for branch in branches {
                apply_parameter_overrides(branch, path, replacements, references);
            }
        }
    }
}

type Paths = BTreeMap<String, PathBuf>;

#[derive(Default)]
pub(in crate::subc) struct Registry {
    // Both setting updates and file callbacks serialize behind this lock. The wire
    // readers only see complete, immutable snapshots, and never wait on file I/O.
    watches: Mutex<BTreeMap<PathBuf, ConfigFileWatch>>,
    snapshot: RwLock<Arc<Snapshot>>,
    /// What a catalog without a project follows, kept here because every change
    /// of the person's own settings already reaches this registry.
    user_head: RwLock<Option<HeadSettings>>,
}

#[derive(Default)]
struct Snapshot {
    entries: BTreeMap<String, Entry>,
    advertised: bool,
}

struct Entry {
    path: PathBuf,
    digest: Option<String>,
    text: Result<Arc<Text>, String>,
}

pub(in crate::subc) struct Selection {
    pub(super) name: String,
    pub(super) digest: String,
    pub(super) text: Arc<Text>,
}

impl Selection {
    pub(super) fn replace_guides(
        &self,
        guides: &mut BTreeMap<String, CapabilityGuide>,
        references: &mut OverrideReferences<'_>,
    ) {
        for (id, guide) in guides {
            if let Some(replacement) = self.text.guides.get(id) {
                references.observe(replacement);
                guide.guide.clone_from(replacement);
                guide.sections.clear();
            }
        }
    }
}

/// A warning never edits the person's text or prints it in the log.
pub(super) struct OverrideReferences<'a> {
    served: &'a [&'a str],
    missing: BTreeSet<String>,
}

impl<'a> OverrideReferences<'a> {
    pub(super) fn new(served: &'a [&'a str]) -> Self {
        Self {
            served,
            missing: BTreeSet::new(),
        }
    }

    pub(super) fn observe(&mut self, text: &str) {
        self.missing.extend(
            explicit_tool_names(text)
                .filter(|name| !self.served.contains(name))
                .map(str::to_owned),
        );
    }

    pub(super) fn warn(self, selected: &Selection) {
        if !self.missing.is_empty() {
            log::warn!(
                "catalog text override {:?} names unserved tools: {}",
                selected.name,
                self.missing.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
    }
}

/// Detect explicit spellings and simple calls, not every ordinary use of verbs
/// like "read" or "edit". This is diagnostic only; it does not interpret prose.
pub(super) fn explicit_tool_names(text: &str) -> impl Iterator<Item = &str> {
    let separator = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    let mut start = 0;
    text.split_inclusive(separator).filter_map(move |chunk| {
        let before = &text[..start];
        start += chunk.len();
        let word = chunk.trim_end_matches(separator);
        let after = &text[start - (chunk.len() - word.len())..];
        let explicit = word.contains('_')
            || after.starts_with('(')
            || (before.ends_with('`') && after.starts_with('`'))
            || after
                .strip_prefix(' ')
                .and_then(|tail| tail.split(separator).next())
                == Some("tool")
            || before
                .split(separator)
                .rfind(|word| !word.is_empty())
                .is_some_and(|verb| {
                    verb.eq_ignore_ascii_case("use") || verb.eq_ignore_ascii_case("call")
                });
        (explicit && crate::tool_gate::canonical_tool_name(word).is_some()).then_some(word)
    })
}

fn valid_name(name: &str) -> bool {
    let first = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(first)
        && bytes.all(|c| first(c) || matches!(c, b'.' | b'_' | b'-'))
}

fn refusal(reason: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody::new("invalid_request", message)
        .with_detail(json!({"field": "params.text_override", "reason": reason}))
}

fn invalid_override(name: &str, reason: impl std::fmt::Display) -> ErrorBody {
    refusal(
        OVERRIDE_INVALID,
        format!("catalog text override {name:?} is invalid: {reason}"),
    )
}

pub(super) fn request_name(value: &Value) -> Result<&str, ErrorBody> {
    value
        .as_str()
        .filter(|name| valid_name(name))
        .ok_or_else(|| {
            refusal(
                UNKNOWN_OVERRIDE,
                "params.text_override must name a configured catalog text override",
            )
        })
}

fn load(name: &str, path: &Path) -> Entry {
    let mut digest = None;
    let read = || -> Result<Vec<u8>, String> {
        if !path.is_absolute() {
            return Err("override path must be absolute".into());
        }
        let read_error = |error| format!("cannot read override: {error}");
        if !path.metadata().map_err(read_error)?.is_file() {
            return Err("override path must name a regular file".into());
        }
        std::fs::read(path).map_err(read_error)
    };
    let bytes = read().map(|bytes| {
        digest = Some(format!("{:x}", Sha256::digest(&bytes)));
        bytes
    });
    let text = if !valid_name(name) {
        Err("override name must match ^[a-z0-9][a-z0-9._-]{0,63}$".into())
    } else {
        bytes.and_then(|bytes| {
            let text: Text = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            text.validate()?;
            Ok(Arc::new(text))
        })
    };
    Entry {
        path: path.to_owned(),
        digest,
        text,
    }
}

impl Registry {
    pub(in crate::subc) fn configure(self: &Arc<Self>, config: &crate::config::Config) {
        let paths = &config.text_overrides;
        let mut watches = self.watches.lock();
        watches.retain(|path, _| paths.values().any(|candidate| candidate == path));
        for path in paths.values().filter(|path| path.is_absolute()) {
            watches.entry(path.clone()).or_insert_with(|| {
                let registry = Arc::downgrade(self);
                let changed = path.clone();
                ConfigFileWatch::start_with_catch_up(
                    path.clone(),
                    Arc::new(move || {
                        if let Some(registry) = registry.upgrade() {
                            registry.reload(&changed);
                        }
                    }),
                )
            });
        }
        self.publish(paths);
        *self.user_head.write() = Some(HeadSettings::from_config(config));
    }

    /// The person's own settings, or an empty settings file's when none were
    /// published.
    pub(in crate::subc) fn user_head(&self) -> HeadSettings {
        let published = *self.user_head.read();
        published.unwrap_or_else(|| {
            let config = crate::subc_config::catalog_user_config(None).unwrap_or_default();
            HeadSettings::from_config(&config)
        })
    }

    fn reload(&self, changed: &Path) {
        let watches = self.watches.lock();
        if !watches.contains_key(changed) {
            return;
        }
        let previous = self.snapshot.read().clone();
        let paths = previous
            .entries
            .iter()
            .map(|(name, entry)| (name.clone(), entry.path.clone()))
            .collect();
        self.publish(&paths);
    }

    fn publish(&self, paths: &Paths) {
        let entries: BTreeMap<_, _> = paths
            .iter()
            .map(|(name, path)| (name.clone(), load(name, path)))
            .collect();
        // A named override can be configured even when its file is broken.
        let advertised = entries.keys().any(|name| valid_name(name));
        *self.snapshot.write() = Arc::new(Snapshot {
            entries,
            advertised,
        });
    }

    pub(super) fn advertised(&self) -> bool {
        self.snapshot.read().advertised
    }

    pub(in crate::subc) fn resolve(
        &self,
        request: &super::CatalogRequest,
    ) -> Result<Option<Selection>, ErrorBody> {
        let Some(value) = request.params.get(PARAM) else {
            return Ok(None);
        };
        let name = request_name(value)?;
        let snapshot = self.snapshot.read();
        let entry = snapshot
            .entries
            .get(name)
            .filter(|_| snapshot.advertised)
            .ok_or_else(|| {
                refusal(
                    UNKNOWN_OVERRIDE,
                    format!("no catalog text override {name:?} is available"),
                )
            })?;
        let text = entry
            .text
            .as_ref()
            .map_err(|reason| invalid_override(name, reason))?;
        Ok(Some(Selection {
            name: name.into(),
            digest: entry
                .digest
                .clone()
                .expect("validated override has file bytes"),
            text: text.clone(),
        }))
    }

    pub(in crate::subc) fn status(&self) -> Option<Value> {
        let snapshot = self.snapshot.read().clone();
        if snapshot.entries.is_empty() {
            return None;
        }
        let powershell = crate::bash_background::powershell_available();
        Some(Value::Array(snapshot.entries.iter().map(|(name, entry)| {
            let mut item = json!({"name": name, "path": entry.path, "digest": entry.digest});
            match &entry.text {
                Ok(text) => {
                    let hidden = text.tools.iter().filter_map(|(name, tool)| tool.hidden.then_some(name)).collect::<Vec<_>>();
                    // Overrides serve runner sessions, which never apply `disabled_tools`.
                    let effective = |preset| {
                        let mut tools = super::tools_for_session(preset, &[], powershell, false, false);
                        text.hide_tools(&mut tools, |_| None);
                        tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>()
                    };
                    item["valid"] = json!(true);
                    item["hidden_tools"] = json!(hidden);
                    item["effective_tools"] = json!({"head": effective(CatalogPreset::Head), "worker": effective(CatalogPreset::Worker)});
                }
                Err(reason) => {
                    item["valid"] = json!(false);
                    item["reason"] = json!(reason);
                    item["hidden_tools"] = json!([]);
                    item["effective_tools"] = Value::Null;
                }
            }
            item
        }).collect()))
    }
}
