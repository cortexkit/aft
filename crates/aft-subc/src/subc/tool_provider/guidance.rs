//! Embedded runner guidance, checked against declared facts before rendering.

use std::sync::LazyLock;

use cortexkit_persona::{FactsShape, GuidanceSet, PersonaError, RenderLimits};
use cortexkit_role_tool_provider::{SystemTextFacts, SYSTEM_TEXT_FACTS_SCHEMA};
use serde_json::{json, Value};

use super::CatalogPreset;

const TOOL_KEYS: &[&str] = &[
    "search",
    "grep",
    "outline",
    "zoom",
    "callgraph",
    "inspect",
    "read",
    "bash",
    "bash_watch",
    "bash_status",
];

/// The macOS-only worker Commands sentence, in the exact approved wording.
/// Tests pin its presence when AFT runs on macOS and its absence elsewhere.
#[cfg(any(test, feature = "test-hooks"))]
pub const MACOS_PS_NOTE: &str = "On macOS the sandbox can't run setuid tools such as `ps` and `top` (they fail with EPERM); use `pgrep`/`pkill`, or run tests that need `ps` with `runon`.";

static GUIDANCE: LazyLock<GuidanceSet> = LazyLock::new(|| {
    checked_set([
        ("main", include_str!("guidance/main.j2")),
        ("code", include_str!("guidance/code.j2")),
        ("commands", include_str!("guidance/commands.j2")),
        ("scope", include_str!("guidance/scope.j2")),
    ])
    .expect("embedded AFT runner guidance must use only declared facts")
});

pub fn checked_set(
    templates: impl IntoIterator<Item = (&'static str, &'static str)>,
) -> Result<GuidanceSet, PersonaError> {
    let tools: serde_json::Map<String, Value> = TOOL_KEYS
        .iter()
        .map(|name| ((*name).into(), json!({"type": "string"})))
        .collect();
    let shape = FactsShape::from_json_schema(&json!({
        "type": "object",
        "properties": {
            "preset": {"type": "string"},
            "os": {"type": "string"},
            "facts": serde_json::from_str::<Value>(SYSTEM_TEXT_FACTS_SCHEMA)
                .expect("published SystemTextFacts schema must be JSON"),
            "tools": {"type": "object", "properties": tools},
            "worker": {"type": "boolean"},
            "hashline_tags": {"type": "string"}
        }
    }))?;
    let set = GuidanceSet::new(templates)?;
    set.check(&shape)?;
    Ok(set)
}

pub fn render_facts(
    preset: CatalogPreset,
    facts: Option<&SystemTextFacts>,
    spell: &dyn Fn(&str) -> Option<String>,
    worker: bool,
    hashline_tags: Option<&str>,
) -> Value {
    // Core's plan facts remain separate from AFT's served names: a plan's tool
    // list must never make guidance name a tool this catalog does not serve.
    let tools: serde_json::Map<String, Value> = TOOL_KEYS
        .iter()
        .map(|name| ((*name).into(), json!(spell(name).unwrap_or_default())))
        .collect();
    let mut rendered = json!({
        "preset": preset.name(),
        // The host OS AFT runs on, mirroring cfg!(target_os): "macos",
        // "linux", "windows", and so on. Templates use it only to hide
        // platform-specific notes from other platforms.
        "os": std::env::consts::OS,
        "tools": tools,
        "worker": worker,
        "hashline_tags": hashline_tags.unwrap_or_default()
    });
    if let Some(facts) = facts {
        rendered["facts"] = serde_json::to_value(facts).expect("SystemTextFacts must serialize");
    }
    rendered
}

pub fn render(
    preset: CatalogPreset,
    facts: Option<&SystemTextFacts>,
    spell: &dyn Fn(&str) -> Option<String>,
    worker: bool,
    hashline_tags: Option<&str>,
) -> String {
    GUIDANCE
        .render(
            "main",
            &render_facts(preset, facts, spell, worker, hashline_tags),
            RenderLimits::default(),
        )
        .expect("checked AFT runner guidance must render from catalog facts")
        .text
}
