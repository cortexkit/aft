//! What a reply says or shows because of the arguments its call was sent with.

use std::path::Path;

use serde_json::Value;

use super::{coerce_boolean, FormatContext, OutlineMode};
use crate::protocol::Response;
use crate::subc_translate::clear_meaning;

/// How a call's arguments were taken, where that differs from what was sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArgumentNotes {
    /// Arguments the tool doesn't have, which the call ran without.
    pub ignored: Vec<String>,
    /// How a `read` took an end line that lies before its start line.
    read_count: Option<String>,
}

impl ArgumentNotes {
    pub(super) fn for_call(&self, bare_name: &str, arguments: &Value) -> Self {
        Self {
            ignored: self.ignored.clone(),
            read_count: (bare_name == "read")
                .then(|| clear_meaning::read_count_note(arguments))
                .flatten(),
        }
    }
}

/// Put the notes above the reply.
pub(crate) fn prepend_argument_notes(
    bare_name: &str,
    response: &Response,
    ctx: &FormatContext,
    text: &mut String,
) {
    let _names = ctx.reply_tool_names.enter();
    let notes = &ctx.argument_notes;
    let ignored = clear_meaning::ignored_arguments_note(bare_name, &notes.ignored);
    // A failed read has no lines to describe.
    let counted = notes.read_count.clone().filter(|_| response.success);
    for note in [counted, ignored].into_iter().flatten() {
        text.insert_str(0, &format!("{note}\n"));
    }
}

pub(super) fn bash_output_mode_for_call(bare_name: &str, arguments: &Value) -> Option<String> {
    if bare_name != "bash_status" {
        return None;
    }
    let obj = arguments.get("params").unwrap_or(arguments).as_object()?;
    obj.get("output_mode")
        .or_else(|| obj.get("outputMode"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub(super) fn agent_specified_read_range(arguments: &Value) -> bool {
    let Some(obj) = arguments.as_object() else {
        return false;
    };
    obj.contains_key("startLine")
        || obj.contains_key("endLine")
        || obj.contains_key("offset")
        || obj.contains_key("limit")
}

pub(super) fn outline_mode_for_call(
    bare_name: &str,
    arguments: &Value,
    _project_root: &Path,
) -> OutlineMode {
    if bare_name == "outline"
        && arguments
            .get("files")
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
    {
        OutlineMode::Files
    } else {
        OutlineMode::Text
    }
}

pub(super) fn callgraph_op_for_call(bare_name: &str, arguments: &Value) -> Option<String> {
    if bare_name != "callgraph" {
        return None;
    }
    arguments
        .as_object()
        .and_then(|obj| obj.get("op"))
        .and_then(Value::as_str)
        .filter(|op| !op.is_empty())
        .map(str::to_string)
}

pub(super) fn callgraph_include_unresolved_for_call(bare_name: &str, arguments: &Value) -> bool {
    if bare_name != "callgraph" {
        return false;
    }
    arguments
        .as_object()
        .and_then(|obj| obj.get("includeUnresolved"))
        .is_some_and(coerce_boolean)
}

pub(super) fn zoom_target_label_for_call(bare_name: &str, arguments: &Value) -> Option<String> {
    if bare_name != "zoom" {
        return None;
    }
    let obj = arguments.as_object()?;
    obj.get("batch")
        .and_then(Value::as_array)
        .filter(|entries| entries.len() == 1)
        .and_then(|entries| entries[0].get("target"))
        .or_else(|| obj.get("target"))
        .or_else(|| obj.get("path"))
        .or_else(|| obj.get("filePath"))
        .or_else(|| obj.get("url"))
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
}

pub(super) fn ast_replace_dry_run_for_call(bare_name: &str, arguments: &Value) -> bool {
    if bare_name != "ast_replace" {
        return false;
    }
    arguments
        .as_object()
        .and_then(|obj| obj.get("dryRun").or_else(|| obj.get("dry_run")))
        .is_some_and(coerce_boolean)
}

pub(super) fn move_string_arg_for_call(
    bare_name: &str,
    arguments: &Value,
    key: &str,
) -> Option<String> {
    if bare_name != "move" {
        return None;
    }
    arguments
        .as_object()
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub(super) fn safety_string_arg_for_call(
    bare_name: &str,
    arguments: &Value,
    key: &str,
) -> Option<String> {
    if bare_name != "safety" {
        return None;
    }
    arguments
        .as_object()
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}
