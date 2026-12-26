//! Admission of calls whose meaning is clear although an argument isn't in the
//! served schema (see `crate::subc_translate::clear_meaning`).
//!
//! The rewritten arguments must be the ones that run: the commands also take
//! arguments that only AFT's own hosts may set, and an unknown argument that
//! stayed in the call could be one of them.

use super::*;
use crate::subc_translate::clear_meaning::{
    call_only_reads, drop_unknown_arguments, rename_sister_arguments,
};
use cortexkit_role_tool_provider::call::{ToolCallRequest, VersionedSchemaPin};

/// Older spellings that a tool still takes at admission although its schema
/// doesn't name them. They are resolved there, never dropped.
fn takes_older_spelling(tool: &str, argument: &str) -> bool {
    match tool {
        "read" => argument == "filePath",
        "zoom" => matches!(
            argument,
            "targets" | "target" | "path" | "filePath" | "url" | "symbols"
        ),
        _ => false,
    }
}

/// Rewrite a call's arguments to those the tool has: a sister tool's name for
/// one becomes the tool's own, and a call that only reads loses those the tool
/// doesn't have. Returns the names of the lost ones.
pub(in crate::subc) fn settle_arguments(
    name: &str,
    arguments: &mut Value,
) -> Result<Vec<String>, ErrorBody> {
    let only_reads = call_only_reads(name, arguments);
    let Some(properties) = served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == name)
        .and_then(|tool| tool.maximal().input_schema["properties"].as_object())
    else {
        return Ok(Vec::new());
    };
    let Some(arguments) = arguments.as_object_mut() else {
        return Ok(Vec::new());
    };
    rename_sister_arguments(name, arguments)
        .map_err(|error| errors::invalid_request("arguments", error.message))?;
    if !only_reads {
        return Ok(Vec::new());
    }
    Ok(drop_unknown_arguments(arguments, |argument| {
        properties.contains_key(argument) || takes_older_spelling(name, argument)
    }))
}

/// Whether the call was made from a catalog that isn't this version's. There
/// an argument unknown here may be one that the catalog really offered, so
/// dropping it would lose what the caller asked for.
fn pinned_to_another_catalog(call: &ToolCallRequest, name: &str) -> bool {
    let Some(pin) = call.schema_pin.as_deref() else {
        return false;
    };
    let digest = match VersionedSchemaPin::parse(pin) {
        Ok(VersionedSchemaPin::Tp1(pin)) => pin.schema_digest,
        Ok(VersionedSchemaPin::Tp2(pin)) => pin.schema_digest,
        _ => return true,
    };
    !legacy_file_path_digests(name).contains(&digest)
        && !versions::current_pin_tools()
            .any(|tool| tool.name == name && tool.schema_digest == digest)
}

/// [`settle_arguments`] on a copy of `call`, for the checks before it runs.
/// `None` when nothing needs rewriting, so a large `write` isn't copied, and
/// for a call from another catalog version, whose unknown arguments are refused.
pub(super) fn settled(
    call: &ToolCallRequest,
    name: &str,
) -> Result<Option<(ToolCallRequest, Vec<String>)>, ErrorBody> {
    let served = served_tools(CatalogPreset::Worker)
        .iter()
        .find(|tool| tool.catalog.name == name)
        .and_then(|tool| tool.maximal().input_schema["properties"].as_object());
    let known = served.is_none_or(|properties| {
        call.arguments
            .as_object()
            .is_none_or(|arguments| arguments.keys().all(|key| properties.contains_key(key)))
    });
    if known || pinned_to_another_catalog(call, name) {
        return Ok(None);
    }
    let mut call = call.clone();
    let ignored = settle_arguments(name, &mut call.arguments)?;
    Ok(Some((call, ignored)))
}

/// The refusal for a call that can't run without the argument it doesn't have:
/// a required one is missing, so the unknown one probably stood for it.
pub(super) fn missing_beside_unknown(
    name: &str,
    ignored: &[String],
    arguments: &serde_json::Map<String, Value>,
    schema: &Value,
) -> Option<ErrorBody> {
    let unknown = ignored.first()?;
    schema["required"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .any(|required| !arguments.contains_key(required))
        .then(|| {
            let properties = schema["properties"].as_object();
            unserved_argument(name, unknown, properties.expect("embedded tool schema"))
        })
}
