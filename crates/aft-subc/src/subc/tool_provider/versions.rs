//! Tool versions are independent of the legacy catalog's semantics counters.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use cortexkit_role_tool_provider::{
    call::{SchemaPin, ToolCallRequest, ToolMajorPin, VersionedSchemaPin},
    catalog::{CatalogTool, ToolVersion},
    errors,
};
use serde_json::{json, Value};
use subc_protocol::ErrorBody;

use super::{legacy_file_path_digests, served_tools, CallerRole, CatalogPreset, ServedTool};

// Runners must read versioned schema pins (tp2) before AFT advertises tool versions.
const PUBLISH_TOOL_VERSIONS: bool = true;
const INITIAL: ToolVersion = ToolVersion::new(1, 0, 0);
const VERSIONS: &[(&str, ToolVersion)] = &[
    ("ast_replace", ToolVersion::new(1, 2, 0)),
    ("ast_search", ToolVersion::new(1, 2, 0)),
    // Bash briefly served major 2 and rolled it back. Do not revive its pins.
    ("bash", ToolVersion::new(3, 3, 0)),
    ("bash_kill", INITIAL),
    ("bash_status", ToolVersion::new(1, 1, 0)),
    ("bash_watch", ToolVersion::new(1, 1, 0)),
    ("bash_write", INITIAL),
    ("callgraph", ToolVersion::new(1, 1, 0)),
    ("conflicts", ToolVersion::new(1, 2, 0)),
    ("delete", ToolVersion::new(1, 1, 0)),
    ("edit", ToolVersion::new(1, 1, 1)),
    ("glob", ToolVersion::new(1, 1, 0)),
    ("grep", ToolVersion::new(1, 2, 0)),
    ("inspect", ToolVersion::new(1, 3, 0)),
    ("move", ToolVersion::new(1, 1, 0)),
    ("outline", ToolVersion::new(1, 3, 0)),
    ("patch", ToolVersion::new(1, 2, 0)),
    ("powershell", ToolVersion::new(2, 0, 0)),
    ("read", ToolVersion::new(1, 1, 0)),
    ("safety", ToolVersion::new(1, 1, 0)),
    ("search", ToolVersion::new(1, 4, 0)),
    ("write", INITIAL),
    ("zoom", ToolVersion::new(1, 2, 0)),
];

// This history is frozen independently of today's schemas and version table.
// A version bump must not silently remap a legacy caller to the new major.
#[derive(serde::Deserialize)]
struct ShippedPins {
    schema_pins: BTreeMap<String, u64>,
    #[cfg(test)]
    definitions: BTreeMap<String, tests::DefinitionPin>,
}

static SHIPPED: LazyLock<ShippedPins> = LazyLock::new(|| {
    serde_json::from_str(include_str!("shipped_pins.json")).expect("shipped tool pin history")
});

pub(in crate::subc) fn shipped_major(pin: &str) -> Option<u64> {
    SHIPPED.schema_pins.get(pin).copied()
}

pub(super) fn accepts_retired_status_pin(call: &ToolCallRequest) -> bool {
    if call.name != "status" {
        return false;
    }
    let Some(encoded) = call.schema_pin.as_deref() else {
        return false;
    };
    match VersionedSchemaPin::parse(encoded) {
        Ok(VersionedSchemaPin::Tp1(pin)) if pin.tool == "status" => {
            shipped_major(encoded) == Some(1)
        }
        Ok(VersionedSchemaPin::Tp2(pin)) if pin.tool == "status" && pin.major == 1 => {
            // Status was published with one schema and semantics version 1.
            SchemaPin::new("status", pin.schema_digest, 1)
                .encode()
                .is_ok_and(|legacy| shipped_major(&legacy) == Some(pin.major))
        }
        _ => false,
    }
}

fn legacy_admission_major(pin: &str) -> Option<u64> {
    shipped_major(pin).or_else(|| {
        let old_patch = rename_pin(pin, "patch", "apply_patch")?;
        shipped_major(&old_patch)
    })
}

/// Bash 1.1 reused the short-lived major-two schemas. Calls with their legacy
/// pins still use major one; historical display records also use these digests.
pub(in crate::subc) fn was_bash_1_1_legacy_pin(pin: &SchemaPin) -> bool {
    pin.tool == "bash"
        && pin.semantics == super::super::tool_views::BASH_SEMANTICS
        && matches!(
            pin.schema_digest.as_str(),
            "c0483a7bcb53cbe7b3779c216e2eb7b238a6d6348254d98b46ac985decccc9b0"
                | "b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629"
        )
}

/// Current schemas across presets, including schemas offered only on some routes.
pub(in crate::subc) fn current_pin_tools() -> impl Iterator<Item = &'static CatalogTool> {
    let head = [
        &super::RUNNER_HEAD_TOOLS.hashline_edit,
        &super::RUNNER_HEAD_TOOLS.bash_watch,
    ];
    CatalogPreset::ALL
        .into_iter()
        .flat_map(served_tools)
        .chain(head)
        .flat_map(|tool| {
            [
                Some(&tool.catalog),
                tool.with_ref.as_ref(),
                tool.with_runon.as_ref(),
                tool.with_local_secrets[0].as_ref(),
                tool.with_local_secrets[1].as_ref(),
                tool.without_escape.as_ref().map(|(local, _)| local),
                tool.without_escape
                    .as_ref()
                    .and_then(|(_, remote)| remote.as_ref()),
                tool.without_escape_local_secrets[0].as_ref(),
                tool.without_escape_local_secrets[1].as_ref(),
            ]
            .into_iter()
            .flatten()
        })
}

/// A same-major call can carry an older or unknown digest. Only an exact
/// match tells us which arguments the caller's shell schema advertised.
pub(in crate::subc) fn shell_pin_has_escape(encoded: &str) -> Option<bool> {
    let pin = VersionedSchemaPin::parse(encoded).ok()?;
    let name = crate::tool_gate::canonical_tool_name(pin.tool()).unwrap_or(pin.tool());
    if !matches!(name, "bash" | "powershell") {
        return None;
    }
    current_pin_tools()
        .find(|tool| tool.name == name && tool.schema_digest == digest(&pin))
        .map(|tool| {
            tool.input_schema["properties"]
                .get("escape_sandbox")
                .is_some()
        })
}

#[cfg(feature = "test-hooks")]
static VERSION_PROBE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("AFT_TEST_CONFORMANCE_TOOL_VERSIONS").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        },
    );

pub(super) fn version(name: &str) -> ToolVersion {
    let version = VERSIONS
        .iter()
        .find(|(tool, _)| *tool == name)
        .expect("every served tool has a version")
        .1;
    #[cfg(feature = "test-hooks")]
    if *VERSION_PROBE == Some(true) && name == "read" {
        return ToolVersion::new(version.major, version.minor + 1, version.patch);
    }
    version
}

pub(super) fn validator_schema(tool: &CatalogTool) -> Cow<'_, Value> {
    if tool.name != "bash" {
        return Cow::Borrowed(&tool.input_schema);
    }
    // Advertise a required description to new callers, but let calls that
    // omit it keep using the command as their row title.
    let mut schema = tool.input_schema.clone();
    schema["required"]
        .as_array_mut()
        .expect("bash has required arguments")
        .retain(|field| field != "description");
    Cow::Owned(schema)
}

pub(super) fn prepare_catalog(tools: &mut [CatalogTool]) {
    #[cfg(feature = "test-hooks")]
    let publish = VERSION_PROBE.unwrap_or(PUBLISH_TOOL_VERSIONS);
    #[cfg(not(feature = "test-hooks"))]
    let publish = PUBLISH_TOOL_VERSIONS;
    #[cfg(test)]
    let publish = CATALOG_PUBLICATION
        .with(|value| value.get())
        .unwrap_or(publish);
    if !publish {
        for tool in tools {
            tool.version = None;
        }
    }
}

#[cfg(test)]
thread_local! {
    static CATALOG_PUBLICATION: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Render archived catalog fixtures in their original wire format even after
/// production catalogs start advertising versions.
#[cfg(test)]
pub(super) fn legacy_catalog() -> impl Drop {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CATALOG_PUBLICATION.with(|value| value.set(self.0));
        }
    }
    Restore(CATALOG_PUBLICATION.with(|value| value.replace(Some(false))))
}

pub(super) fn admit_pin(
    call: &ToolCallRequest,
    encoded: &str,
    role: CallerRole,
    served: &ServedTool,
    hashline_edit: bool,
) -> Result<(), ErrorBody> {
    let pin = VersionedSchemaPin::parse(encoded)
        .map_err(|error| errors::invalid_request("schema_pin", error.to_string()))?;
    let head_watch = (role == CallerRole::Head && call.name == "bash_watch")
        .then(|| &super::RUNNER_HEAD_TOOLS.bash_watch.catalog);
    let preferred = if role.is_worker() || hashline_edit {
        &served.catalog
    } else {
        served_tools(CatalogPreset::Head)
            .iter()
            .find(|entry| entry.catalog.name == call.name)
            .map_or(head_watch.unwrap_or(&served.catalog), |entry| {
                &entry.catalog
            })
    };
    let candidates = [
        head_watch,
        Some(preferred),
        Some(&served.catalog),
        served.with_runon.as_ref(),
        served.with_ref.as_ref(),
        served.with_local_secrets[0].as_ref(),
        served.with_local_secrets[1].as_ref(),
        served.without_escape.as_ref().map(|(local, _)| local),
        served
            .without_escape
            .as_ref()
            .and_then(|(_, remote)| remote.as_ref()),
        served.without_escape_local_secrets[0].as_ref(),
        served.without_escape_local_secrets[1].as_ref(),
    ];
    let major = match &pin {
        VersionedSchemaPin::Tp2(pin) => pin.major,
        VersionedSchemaPin::Tp1(pin) if call.name == "bash" && was_bash_1_1_legacy_pin(pin) => 1,
        VersionedSchemaPin::Tp1(pin) => {
            // The head-only watch grammar is not a worker tool, and the
            // hashline edit grammar is only available on a hashline route.
            let other_grammar = (head_watch.is_none()
                && call.name == "bash_watch"
                && pin.schema_digest == super::RUNNER_HEAD_TOOLS.bash_watch.catalog.schema_digest)
                || (!hashline_edit
                    && call.name == "edit"
                    && pin.schema_digest
                        == super::RUNNER_HEAD_TOOLS.hashline_edit.catalog.schema_digest);
            // Admission has normalized the name, but the old tool's
            // shipped pins remain the source of truth for their major.
            match legacy_admission_major(encoded).filter(|_| !other_grammar) {
                Some(major) => major,
                None => {
                    // Early argument validation accepts the `sudo` field. The
                    // unknown-pin refusal still reports the original Bash digest.
                    let validator_tool = served.without_local_secrets();
                    return Err(legacy_refusal(
                        pin,
                        preferred,
                        head_watch,
                        served,
                        validator_tool,
                    ));
                }
            }
        }
        _ => {
            return Err(errors::invalid_request(
                "schema_pin",
                "unknown schema pin scheme",
            ))
        }
    };
    let current = candidates
        .into_iter()
        .flatten()
        .find(|tool| tool.schema_digest == digest(&pin))
        .unwrap_or(preferred);
    if major != current.version.expect("served tool has a version").major {
        return Err(errors::tool_major_changed(
            &call.name,
            encoded,
            &current.schema_pin().encode().expect("current pin"),
        ));
    }
    Ok(())
}

fn legacy_refusal(
    pin: &SchemaPin,
    preferred: &CatalogTool,
    head_watch: Option<&CatalogTool>,
    served: &ServedTool,
    validator_tool: &CatalogTool,
) -> ErrorBody {
    let head_watch = head_watch.filter(|entry| entry.schema_digest == pin.schema_digest);
    if pin.schema_digest == validator_tool.schema_digest
        || pin.schema_digest == served.catalog.schema_digest
        || served
            .without_escape
            .as_ref()
            .is_some_and(|(local, remote)| {
                pin.schema_digest == local.schema_digest
                    || remote
                        .as_ref()
                        .is_some_and(|remote| pin.schema_digest == remote.schema_digest)
            })
        || legacy_file_path_digests(&pin.tool).contains(&pin.schema_digest)
        || head_watch.is_some()
    {
        let semantics = head_watch.map_or_else(
            || {
                if pin.tool == "bash_watch" {
                    validator_tool.semantics
                } else {
                    preferred.semantics
                }
            },
            |entry| entry.semantics,
        );
        if pin.semantics != semantics {
            return ErrorBody::new(errors::TOOL_SEMANTICS_CHANGED, "semantics pin is stale")
                .with_detail(
                    json!({"tool": pin.tool, "expected": pin.semantics, "current": semantics}),
                );
        }
    }
    ErrorBody::new(errors::TOOL_SCHEMA_CHANGED, "schema pin is stale").with_detail(
        json!({"tool": pin.tool, "expected": pin.schema_digest, "current": validator_tool.schema_digest}),
    )
}

fn digest(pin: &VersionedSchemaPin) -> &str {
    match pin {
        VersionedSchemaPin::Tp1(pin) => &pin.schema_digest,
        VersionedSchemaPin::Tp2(pin) => &pin.schema_digest,
        _ => unreachable!("unrecognized versioned pin"),
    }
}

pub(super) fn takes_hashline_arm(call: &ToolCallRequest) -> bool {
    match call
        .schema_pin
        .as_deref()
        .and_then(|pin| VersionedSchemaPin::parse(pin).ok())
    {
        Some(VersionedSchemaPin::Tp1(pin)) => {
            pin.schema_digest == super::RUNNER_HEAD_TOOLS.hashline_edit.catalog.schema_digest
        }
        // A tp2 caller can have a digest from another minor. Its arguments
        // still identify which of the two edit grammars it uses.
        _ => call.arguments.get("patch").is_some(),
    }
}

pub(super) fn rename_pin(encoded: &str, from: &str, to: &str) -> Option<String> {
    let pin = VersionedSchemaPin::parse(encoded).ok()?;
    if pin.tool() != from {
        return None;
    }
    match pin {
        VersionedSchemaPin::Tp1(pin) => SchemaPin::new(to, pin.schema_digest, pin.semantics)
            .encode()
            .ok(),
        VersionedSchemaPin::Tp2(pin) => ToolMajorPin::new(to, pin.schema_digest, pin.major)
            .encode()
            .ok(),
        _ => None,
    }
}

mod routed;
pub(in crate::subc) use routed::{admit_routed_call, record_pin, route_call};

#[cfg(test)]
mod tests;
