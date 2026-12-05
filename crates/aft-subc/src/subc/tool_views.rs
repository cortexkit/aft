//! View templates answered through `tool.views`. Legacy pins keep their exact
//! views; versioned pins resolve to current or shipped tool definitions so
//! transcripts can still draw calls made against an older schema.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use cortexkit_role_tool_provider::{
    call::{SchemaPin, ToolMajorPin},
    catalog::{CatalogTool, ToolVersion},
    views::{ViewEntry, ViewManifest, ViewTool, ViewsReply, ViewsRequest},
};
use serde::Deserialize;
use serde_json::Value;
use subc_protocol::ErrorBody;

#[cfg(test)]
pub(super) mod checker;
pub(super) mod current;
use super::rich_ui::notices;
use super::tool_provider::versions;

pub const BASH_SEMANTICS: u64 = 3;
pub const BASH_REMOTE_REQUIRED_DESCRIPTION_PIN: &str =
    "tp1:bash:b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629:3";
pub const BASH_LOCAL_REQUIRED_DESCRIPTION_PIN: &str =
    "tp1:bash:c0483a7bcb53cbe7b3779c216e2eb7b238a6d6348254d98b46ac985decccc9b0:3";

#[derive(Clone, Deserialize, serde::Serialize)]
pub struct Definition {
    pub name: String,
    pub input_schema: Value,
    pub semantics: u64,
}
#[derive(Deserialize)]
pub struct Shipped {
    pub tool: Definition,
    pub history: Vec<ViewManifest>,
}

pub static SHIPPED: LazyLock<BTreeMap<String, Shipped>> = LazyLock::new(|| {
    let mut shipped: BTreeMap<String, Shipped> =
        serde_json::from_str(include_str!("tool_views/shipped.json"))
            .expect("committed view table");
    for (pin, entry) in &mut shipped {
        let digest = cortexkit_role_tool_provider::catalog::schema_digest(&entry.tool.input_schema)
            .expect("shipped schema");
        assert_eq!(
            SchemaPin::new(&entry.tool.name, &digest, entry.tool.semantics)
                .encode()
                .expect("shipped pin"),
            *pin
        );
        current::append(entry);
        if entry.tool.name == "bash" {
            current::append_bash_row(entry);
        }
        current::append_file_page(entry);
    }
    let bash_tail = shipped
        .values()
        .find(|entry| entry.tool.name == "bash" && entry.tool.semantics == BASH_SEMANTICS)
        .expect("shipped bash tail view");
    let manifest = bash_tail.history.last().unwrap().clone();
    // Bash majors 1 and 2 used these schemas. Freeze the last published metadata so
    // older pins keep their view after the current Bash schema changes.
    let previous: BTreeMap<String, Value> =
        serde_json::from_str(include_str!("tool_views/bash-before-escape-schemas.json"))
            .expect("previous bash view schemas");
    for (digest, schema) in previous {
        assert_eq!(
            cortexkit_role_tool_provider::catalog::schema_digest(&schema).unwrap(),
            digest
        );
        let pin = SchemaPin::new("bash", digest, BASH_SEMANTICS);
        assert!(versions::was_bash_1_1_legacy_pin(&pin));
        shipped.insert(
            pin.encode().expect("previous bash schema pin"),
            Shipped {
                tool: Definition {
                    name: "bash".to_owned(),
                    semantics: BASH_SEMANTICS,
                    input_schema: schema,
                },
                history: vec![manifest.clone()],
            },
        );
    }
    for tool in versions::current_pin_tools().filter(|tool| tool.name == "bash") {
        let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .expect("current bash schema pin");
        shipped.entry(pin).or_insert_with(|| Shipped {
            tool: Definition {
                name: tool.name.clone(),
                semantics: tool.semantics,
                input_schema: tool.input_schema.clone(),
            },
            history: vec![manifest.clone()],
        });
    }
    for (pin, entry) in shipped
        .iter_mut()
        .filter(|(_, entry)| entry.tool.name == "bash")
    {
        current::append_bash_neutral_stop(entry);
        let revision = match pin.as_str() {
            BASH_REMOTE_REQUIRED_DESCRIPTION_PIN => 7,
            BASH_LOCAL_REQUIRED_DESCRIPTION_PIN => 6,
            _ if entry.tool.input_schema["properties"]
                .get("escape_sandbox")
                .is_some() =>
            {
                if entry.tool.input_schema["properties"].get("runon").is_some() {
                    7
                } else {
                    6
                }
            }
            _ => continue,
        };
        // Keep the published revisions for the prior Bash pins as well as
        // the local and remote revisions for the new escape schema.
        let manifest = entry.history.last_mut().unwrap();
        manifest.template_revision = manifest.template_revision.max(revision);
    }
    for entry in shipped.values_mut() {
        current::move_to_current_catalog(entry);
    }
    // The new name uses the same file records and templates. Keep the old
    // view entry for OpenCode 1 and transcripts pinned before the rename.
    let patch_view = shipped
        .values()
        .find(|entry| entry.tool.name == "apply_patch")
        .and_then(|entry| entry.history.last())
        .expect("shipped patch view")
        .clone();
    for tool in versions::current_pin_tools().filter(|tool| tool.name == "patch") {
        let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .expect("current patch schema pin");
        shipped.entry(pin).or_insert_with(|| Shipped {
            tool: Definition {
                name: tool.name.clone(),
                semantics: tool.semantics,
                input_schema: tool.input_schema.clone(),
            },
            history: vec![patch_view.clone()],
        });
    }
    for entry in shipped.values_mut() {
        current::append_current_file_page(entry);
    }
    shipped
});

pub fn has_bash_tail(pin: &str) -> bool {
    SHIPPED
        .get(pin)
        .or_else(|| versioned_source(pin).map(|(entry, ..)| entry))
        .is_some_and(|entry| entry.tool.name == "bash" && entry.tool.semantics == BASH_SEMANTICS)
}

pub fn view(pin: &str) -> Option<Cow<'static, ViewManifest>> {
    static VIEWS: LazyLock<BTreeMap<String, ViewManifest>> = LazyLock::new(|| {
        SHIPPED
            .keys()
            .chain(VERSIONED_VIEW_PINS.iter())
            .filter_map(|pin| build_view(pin).map(|view| (pin.clone(), view)))
            .collect()
    });
    VIEWS
        .get(pin)
        .map(Cow::Borrowed)
        .or_else(|| build_view(pin).map(Cow::Owned))
}

fn build_view(pin: &str) -> Option<ViewManifest> {
    if let Some(shipped) = SHIPPED.get(pin) {
        return Some(shipped.history.last()?.clone().with_tool(ViewTool::new(
            &shipped.tool.name,
            shipped.tool.input_schema.clone(),
            shipped.tool.semantics,
        )));
    }
    let (shipped, schema, major) = versioned_source(pin)?;
    // Minor and patch are catalog metadata, not part of a view's identity.
    let tool = ViewTool::new_versioned(
        &shipped.tool.name,
        schema.clone(),
        ToolVersion::new(major, 0, 0),
    );
    Some(shipped.history.last()?.clone().with_tool(tool))
}

fn versioned_source(encoded: &str) -> Option<(&'static Shipped, &'static Value, u64)> {
    let pin = ToolMajorPin::parse(encoded).ok()?;
    let (entry, schema) = versioned_source_for(&pin, versions::current_pin_tools())?;
    Some((entry, schema, pin.major))
}

pub fn versioned_source_for<'a>(
    pin: &ToolMajorPin,
    current: impl Iterator<Item = &'a CatalogTool>,
) -> Option<(&'static Shipped, &'a Value)> {
    if let Some(tool) = current.into_iter().find(|tool| {
        tool.name == pin.tool
            && tool.schema_digest == pin.schema_digest
            && tool
                .version
                .is_some_and(|version| version.major == pin.major)
    }) {
        let legacy = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .ok()?;
        let entry = SHIPPED.get(&legacy).or_else(|| {
            // A current schema variant (such as hashline edit) can use the
            // same record template without having had its own legacy view.
            SHIPPED
                .values()
                .filter(|entry| entry.tool.name == tool.name)
                .max_by_key(|entry| entry.tool.semantics)
        })?;
        return Some((entry, &tool.input_schema));
    }

    let entry = SHIPPED
        .iter()
        .filter(|(encoded, entry)| {
            entry.tool.name == pin.tool
                && SchemaPin::parse(encoded).is_ok_and(|legacy| {
                    legacy.schema_digest == pin.schema_digest
                        && (versions::shipped_major(encoded) == Some(pin.major)
                            || (pin.major == 1 && versions::was_bash_1_1_legacy_pin(&legacy)))
                })
        })
        .map(|(_, entry)| entry)
        .max_by_key(|entry| entry.tool.semantics)?;
    Some((entry, &entry.tool.input_schema))
}

pub static VERSIONED_VIEW_PINS: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    let current = versions::current_pin_tools().filter_map(|tool| {
        SHIPPED
            .values()
            .any(|entry| entry.tool.name == tool.name)
            .then(|| tool.schema_pin().encode().expect("current view pin"))
    });
    let historical = SHIPPED.keys().filter_map(|encoded| {
        let major = versions::shipped_major(encoded)?;
        let legacy = SchemaPin::parse(encoded).expect("shipped view pin");
        let pin = ToolMajorPin::new(legacy.tool, legacy.schema_digest, major)
            .encode()
            .expect("versioned view pin");
        versioned_source(&pin)?;
        Some(pin)
    });
    let before_escape = SHIPPED.keys().filter_map(|encoded| {
        let legacy = SchemaPin::parse(encoded).expect("shipped view pin");
        versions::was_bash_1_1_legacy_pin(&legacy).then(|| {
            ToolMajorPin::new(legacy.tool, legacy.schema_digest, 1)
                .encode()
                .expect("previous bash view pin")
        })
    });
    current.chain(historical).chain(before_escape).collect()
});

pub fn answer(body: Value) -> Result<Value, ErrorBody> {
    let request: ViewsRequest = serde_json::from_value(body).map_err(|_| {
        cortexkit_role_tool_provider::errors::invalid_request("pins", "expected pins array")
    })?;
    request.validate()?;
    let views = request
        .pins
        .iter()
        .map(|pin| {
            (
                pin.clone(),
                view(pin)
                    .map(|view| ViewEntry::Manifest(view.into_owned()))
                    .or_else(|| notices::view(pin).map(ViewEntry::Notice))
                    .unwrap_or(ViewEntry::Unknown),
            )
        })
        .collect();
    let reply = ViewsReply::new(views);
    reply.validate_for(&request)?;
    Ok(serde_json::to_value(reply).expect("view response"))
}

/// The management route serializes this same answer value without an envelope.
/// Definitions are immutable for a process; a catalog revision ships on restart.
pub fn bus_snapshot() -> &'static [(String, Vec<u8>)] {
    static SNAPSHOT: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
        SHIPPED
            .keys()
            .chain(notice_view_pins())
            .chain(VERSIONED_VIEW_PINS.iter())
            .map(|pin| {
                let reply = answer(serde_json::json!({"pins":[pin]})).expect("shipped pin request");
                (
                    pin.clone(),
                    serde_json::to_vec(&reply).expect("view response"),
                )
            })
            .collect()
    });
    &SNAPSHOT
}

pub fn notice_view_pins() -> impl Iterator<Item = &'static String> {
    notices::view_pins()
}
