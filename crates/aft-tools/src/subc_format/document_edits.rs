use std::fmt::Write as _;

use serde_json::Value;

pub(super) fn append_patch(output: &mut String, data: &Value) {
    for file in data
        .pointer("/metadata/files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(edits) = file["document_edits"].as_array() {
            append_diff(output, file["patch"].as_str());
            for edit in edits {
                append_notes(output, edit);
            }
        }
    }
}

pub(super) fn append_hashline(output: &mut String, data: &Value) {
    for document in data["document_files"].as_array().into_iter().flatten() {
        let path = document["filePath"].as_str();
        let patch = data
            .pointer("/metadata/files")
            .and_then(Value::as_array)
            .and_then(|files| {
                files.iter().find(|file| {
                    file["filePath"].as_str() == path || file["relativePath"].as_str() == path
                })
            })
            .and_then(|file| file["patch"].as_str());
        append_diff(output, patch);
        append_notes(output, document);
    }
}

pub(super) fn append_edit(output: &mut String, data: &Value) {
    if data["document_edit"] == true {
        append_diff(
            output,
            data.pointer("/metadata/diff").and_then(Value::as_str),
        );
        append_notes(output, data);
    }
}

fn append_diff(output: &mut String, patch: Option<&str>) {
    if let Some(patch) = patch.filter(|patch| !patch.is_empty()) {
        output.push_str("\n\n");
        output.push_str(patch.trim_end());
    }
}

fn append_notes(output: &mut String, data: &Value) {
    for row in data["document_places"].as_array().into_iter().flatten() {
        if let (Some(side), Some(line), Some(place)) = (
            row["side"].as_str(),
            row["line"].as_u64(),
            row["place"].as_str(),
        ) {
            let _ = write!(output, "\n{side} line {line}: {place}");
        }
    }
    if data["document_places_truncated"] == true {
        output.push_str("\nMore changed line locations aren't shown.");
    }
    for note in data["document_notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        output.push('\n');
        output.push_str(note);
    }
}
