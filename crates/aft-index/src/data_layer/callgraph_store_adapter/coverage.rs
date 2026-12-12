//! Coverage of call edges, independent of symbol parsing.

use super::super::{checkout::CheckoutView, grammar};
use crate::callgraph_store::{facts::utf8_path_key, lang_from_label, lang_label, relative_path};
use crate::protocol::Response;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const CODE: &str = "call_extraction_unsupported";
const MESSAGE: &str =
    "AFT doesn't extract calls from {language} files, so their callers are unknown, not zero.";

pub(super) fn family(label: &str) -> &'static [&'static str] {
    match label {
        "typescript" | "tsx" | "javascript" => &["typescript", "tsx", "javascript"],
        "c" | "cpp" | "cuda" | "metal" | "objc" => &["c", "cpp", "cuda", "metal", "objc"],
        _ => &[],
    }
}

fn lacks_extraction(label: &str) -> bool {
    lang_from_label(label).is_some_and(|lang| crate::calls::call_node_kinds(lang).is_empty())
}

fn checkout_key(view: &CheckoutView, file: &Path) -> Option<String> {
    if file.is_relative() {
        utf8_path_key(file)
    } else {
        relative_path(view.root(), file)
    }
}

fn gap(language: &str) -> Value {
    let name = match language {
        "objc" => "Objective-C",
        "r" => "R",
        _ => crate::grammar_state::display_name(language),
    };
    json!({
        "code": CODE,
        "language": language,
        "message": MESSAGE.replace("{language}", name),
    })
}

/// Refuse an explicit endpoint rather than interpreting missing extraction as an empty graph.
pub fn refusal(id: &str, view: &CheckoutView, file: &Path) -> Option<Response> {
    let relative = checkout_key(view, file)?;
    let state = view.callgraph_state();
    let record = state.get(relative.as_bytes())?;
    if record.kind != aft_store::checkout::PathKind::Text
        || state.skipped_parses().contains_key(relative.as_bytes())
    {
        return None;
    }
    // Files indexed only for TODO comments may still have a recognized language.
    let label = lang_from_label(&record.language)
        .or_else(|| aft_base::lang_id::language_by_extension(file))
        .map(lang_label)?;
    if !lacks_extraction(label) {
        return None;
    }
    let path = view.root().join(relative);
    if !aft_db::read_fence::capture().admits_walk_entry(&path) {
        return None;
    }
    let mut data = gap(label);
    data["path"] = json!(path);
    grammar::gap_response(id, data)
}

/// Keep known edges, noting languages whose readable files could not supply edges.
pub fn disclose(
    response: &mut Response,
    view: &CheckoutView,
    queried_paths: &[&Path],
    admitted: impl Fn(&str) -> bool,
) {
    if !response.success {
        return;
    }
    let state = view.callgraph_state();
    let mut missing: BTreeSet<&str> = queried_paths
        .iter()
        .filter_map(|path| state.get(checkout_key(view, path)?.as_bytes()))
        .flat_map(|record| family(&record.language))
        .copied()
        .filter(|label| lacks_extraction(label))
        .collect();
    if missing.is_empty() {
        return;
    }

    let fence = aft_db::read_fence::capture();
    let mut gaps = Vec::new();
    for record in state.directory_records(b"") {
        let label = record.language.as_str();
        if !missing.contains(label) {
            continue;
        }
        let Ok(path) = std::str::from_utf8(&record.path) else {
            continue;
        };
        if admitted(path) && fence.admits_walk_entry(&view.root().join(path)) {
            missing.remove(label);
            let mut item = gap(label);
            item["kind"] = CODE.into();
            gaps.push(item);
            if missing.is_empty() {
                break;
            }
        }
    }
    if !gaps.is_empty() {
        response.data["complete"] = false.into();
        let existing = response.data.as_object_mut().expect("callgraph response");
        if let Some(existing) = existing
            .entry("gaps")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            existing.extend(gaps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callgraph_coverage_distinguishes_missing_extraction_from_missing_grammar() {
        for language in [
            "bash",
            "scss",
            "vue",
            "html",
            "markdown",
            "json",
            "yaml",
            "pascal",
            "r",
            "groovy",
            "objc",
            "toml",
            "nix",
            "systemverilog",
        ] {
            assert!(lacks_extraction(language), "{language}");
        }
        for language in ["c", "typescript", "python", "hlsl", "unknown"] {
            assert!(!lacks_extraction(language), "{language}");
        }
        let reply = grammar::gap_response("test", gap("systemverilog")).unwrap();
        assert!(!reply.success);
        assert_eq!(reply.data["complete"], false);
        assert_eq!(reply.data["code"], "call_extraction_unsupported");
        assert_eq!(reply.data["language"], "systemverilog");
    }
}
