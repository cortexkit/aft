use super::{confined, CatalogPreset, CatalogTool};
use crate::subc::manifest;
use serde_json::Value;

#[cfg(test)]
pub(in crate::subc) const FIELD: &str = "description_parts";

/// A tool key is independent of the spelling visible in a particular catalog.
fn name_in<'a>(key: &str, served: &'a [&str]) -> Option<&'a str> {
    served
        .iter()
        .copied()
        .find(|&name| name == key)
        .or_else(|| {
            let canonical = crate::tool_gate::canonical_tool_name(key)?;
            served
                .iter()
                .copied()
                .find(|&name| crate::tool_gate::canonical_tool_name(name) == Some(canonical))
        })
}

pub(in crate::subc) fn render(parts: &Value, served: &[&str]) -> String {
    render_with_awaited_work(parts, served, false)
}

/// Flat spellings predate catalog rendering against the actual offered names.
pub(in crate::subc) fn render_flat(parts: &Value, bash: bool) -> String {
    let mut text = String::new();
    let aliases = |key: &str| match key {
        "search" => Some("aft_search"),
        "outline" => Some("aft_outline"),
        "zoom" => Some("aft_zoom"),
        "inspect" if !bash => Some("aft_inspect"),
        "callgraph" if !bash => Some("aft_callgraph"),
        "safety" if !bash => Some("aft_safety"),
        _ => None,
    };
    render_into(parts, &|key| aliases(key).or(Some(key)), false, &mut text);
    text
}

fn render_with_awaited_work(parts: &Value, served: &[&str], awaited_work: bool) -> String {
    let mut output = String::new();
    render_into(
        parts,
        &|key| name_in(key, served),
        awaited_work,
        &mut output,
    );
    output
}

fn render_into<'a>(
    parts: &'a Value,
    name_of: &impl Fn(&'a str) -> Option<&'a str>,
    awaited_work: bool,
    out: &mut String,
) {
    for part in parts.as_array().expect("description parts are a list") {
        if let Some(text) = part.as_str() {
            out.push_str(text);
        } else if let Some(key) = part.get("tool").and_then(Value::as_str) {
            if let Some(name) = name_of(key) {
                if part.get("article").and_then(Value::as_bool) == Some(true) {
                    out.push_str(
                        if name.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']) {
                            "an "
                        } else {
                            "a "
                        },
                    );
                }
                out.push_str(name);
            }
        } else if let Some(needs) = part.get("needs").and_then(Value::as_array) {
            let available = needs.iter().all(|key| {
                name_of(key.as_str().expect("description dependency names a tool")).is_some()
            });
            if let Some(branch) = part.get(if available { "parts" } else { "else" }) {
                render_into(branch, name_of, awaited_work, out);
            }
        } else if let Some(capability) = part.get("needs_capability").and_then(Value::as_str) {
            let available =
                capability == cortexkit_role_agent_orchestrator::AWAITED_WORK && awaited_work;
            if let Some(branch) = part.get(if available { "parts" } else { "else" }) {
                render_into(branch, name_of, awaited_work, out);
            }
        } else if let Some(separator) = part.get("join").and_then(Value::as_str) {
            let mut prefix = part.get("before").and_then(Value::as_str).unwrap_or("");
            let mut item_text = String::new();
            for item in part["items"]
                .as_array()
                .expect("description join has an item list")
            {
                render_into(item, name_of, awaited_work, &mut item_text);
                if !item_text.is_empty() {
                    out.push_str(prefix);
                    out.push_str(&item_text);
                    prefix = separator;
                    item_text.clear();
                }
            }
        } else {
            panic!("unknown generated description part: {part}");
        }
    }
}

pub(super) struct CatalogDescriptions {
    pub preset: CatalogPreset,
    pub runon: bool,
    pub revision_reads: bool,
    pub local_secrets: bool,
    pub confined: bool,
    pub hashline: bool,
    pub worker_watch: bool,
    pub awaited_work: bool,
}

impl CatalogDescriptions {
    pub(super) fn render(&self, tools: &mut [CatalogTool]) {
        let names: Vec<_> = tools.iter().map(|tool| tool.name.clone()).collect();
        let served: Vec<_> = names.iter().map(String::as_str).collect();
        for tool in tools {
            if self.hashline && tool.name == "edit" {
                continue;
            }
            let preset = if self.worker_watch && tool.name == "bash_watch" {
                CatalogPreset::Worker
            } else {
                self.preset
            };
            if let Some(parts) = manifest::catalog_description_parts(
                stock_name(&tool.name),
                preset.name(),
                self.runon,
                self.revision_reads,
                self.local_secrets,
            ) {
                let mut description = render_with_awaited_work(parts, &served, self.awaited_work);
                if self.confined {
                    confined::trim(&mut description);
                }
                tool.description = Some(description);
            }
        }
    }
}

fn stock_name(name: &str) -> &str {
    super::METADATA
        .iter()
        .chain(super::PRESET_ONLY_METADATA)
        .find_map(|&(key, _)| name_in(key, &[name]).map(|_| key))
        .unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_parts_match_shared_vectors() {
        let vectors: Vec<Value> = serde_json::from_str(include_str!(
            "../../../../../test-vectors/tool-description-parts.json"
        ))
        .unwrap();
        for case in vectors {
            let served: Vec<_> = case["served"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(
                render(&case["parts"], &served),
                case["expected"].as_str().unwrap(),
                "{served:?}"
            );
        }
    }
}
