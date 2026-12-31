//! Coverage of call edges, independent of symbol parsing.

use super::super::{checkout::CheckoutView, content, grammar, surfaces::INDEX_GAP_PREVIEW};
use crate::callgraph_store::{facts::utf8_path_key, lang_from_label, relative_path};
use crate::protocol::Response;
use aft_store::checkout::{CheckoutState, PathKind, PathRecord};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub const CODE: &str = "call_extraction_unsupported";
const MESSAGE: &str =
    "AFT doesn't extract calls from {language} files, so their callers are unknown, not zero.";

/// Why the call graph holds nothing of a source file. `aft_inspect` shows the
/// same reasons for files it skips.
const TOO_LARGE: &str = "over the 4 MiB size limit";
const UNREADABLE: &str = "could not be read";
const INVALID_UTF8: &str = "not valid UTF-8";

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
    if !matches!(record.kind, PathKind::Text | PathKind::Large)
        || state.skipped_parses().contains_key(relative.as_bytes())
    {
        return None;
    }
    let label = record.language.as_str();
    // Only replace an empty graph answer; leave missing or failed index entries to the caller.
    if !lacks_extraction(label) || !view.callgraph_has_file(&relative) {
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

/// Keep known edges, noting what could hold more of them: languages whose
/// calls aren't extracted, and source files the graph never got to parse.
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
    let queried: BTreeSet<&str> = queried_paths
        .iter()
        .filter_map(|path| state.get(checkout_key(view, path)?.as_bytes()))
        .map(|record| record.language.as_str())
        .collect();
    if queried.is_empty() {
        return;
    }
    let fence = aft_db::read_fence::capture();
    let readable = |path: &str| admitted(path) && fence.admits_walk_entry(&view.root().join(path));
    disclose_languages(response, state, &queried, &readable);
    // A path that was found is an answer; an unread file can't take it back.
    if !response.data["path"].is_array() {
        // The record of a file that was deleted stays until the next refresh.
        let is_gone = |path: &str| {
            aft_base::bounded_io::metadata(&view.root().join(path))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        disclose_unread_files(response, state, &queried, &readable, &is_gone);
    }
}

fn disclose_languages(
    response: &mut Response,
    state: &CheckoutState,
    queried: &BTreeSet<&str>,
    readable: &impl Fn(&str) -> bool,
) {
    let mut missing: BTreeSet<&str> = queried
        .iter()
        .flat_map(|label| family(label))
        .copied()
        .filter(|label| lacks_extraction(label))
        .collect();
    if missing.is_empty() {
        return;
    }

    let mut gaps = Vec::new();
    for record in state.directory_records(b"") {
        let label = record.language.as_str();
        if !missing.contains(label) {
            continue;
        }
        let Ok(path) = std::str::from_utf8(&record.path) else {
            continue;
        };
        if readable(path) {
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

/// Names source files in the queried languages that the graph has nothing of,
/// so their calls are unknown, not absent. A file that is gone isn't named, but
/// the answer stays incomplete until the refresh has seen that.
fn disclose_unread_files(
    response: &mut Response,
    state: &CheckoutState,
    queried: &BTreeSet<&str>,
    readable: &impl Fn(&str) -> bool,
    is_gone: &impl Fn(&str) -> bool,
) {
    let mut count = 0usize;
    let mut files = Vec::new();
    for record in state.directory_records(b"") {
        let Some(reason) = unread_reason(state, record) else {
            continue;
        };
        let Ok(path) = std::str::from_utf8(&record.path) else {
            continue;
        };
        // An unread file has no recorded language; its name still tells one.
        let language = match record.language.as_str() {
            "" => content::language_for(path, b"").unwrap_or_default(),
            recorded => recorded.to_string(),
        };
        let relevant = queried
            .iter()
            .any(|label| *label == language || family(label).contains(&language.as_str()));
        // A language without call extraction has its own gap.
        if !relevant || lacks_extraction(&language) || !readable(path) {
            continue;
        }
        if is_gone(path) {
            response.data["complete"] = false.into();
            continue;
        }
        count += 1;
        if files.len() < INDEX_GAP_PREVIEW {
            files.push(json!({"file": path, "reason": reason}));
        }
    }
    if count > 0 {
        response.data["complete"] = false.into();
        response.data["skipped_files"] = files.into();
        response.data["skipped_files_count"] = count.into();
    }
}

fn unread_reason(state: &CheckoutState, record: &PathRecord) -> Option<&'static str> {
    match record.kind {
        PathKind::Oversize => Some(TOO_LARGE),
        PathKind::Unreadable => Some(UNREADABLE),
        PathKind::CloudOnly => Some("content is only in the cloud"),
        PathKind::Text | PathKind::Large => (state.skipped_parses().get(record.path.as_slice())?
            == grammar::INVALID_UTF8_REASON)
            .then_some(INVALID_UTF8),
        PathKind::Binary | PathKind::Symlink => None,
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
