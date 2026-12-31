use super::{
    line_text_was_cut, GrepMatch, GrepPageOutput, GrepResult, MatchingFile, RowTexts, WalkBound,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct GrepFacts {
    pub folder: Option<PathBuf>,
    pub shown_files: usize,
    pub shown_hits: usize,
    pub total_hits: usize,
    pub total_files: usize,
    pub complete: bool,
    pub whole_output: bool,
    pub offset: usize,
    pub cut_reasons: Vec<&'static str>,
    pub files: Vec<GrepDetailFile>,
    pub counted_only_files: usize,
    pub counted_only_hits: usize,
    pub omitted_items: usize,
}

pub struct GrepDetailFile {
    pub body: Value,
    pub bytes: usize,
    pub items: usize,
}

/// Collect a prefix of the rendered file entries, charging each matching line
/// before storing it. The record builder budgets the enclosing detail and any
/// displaced input before placing these entries in it.
pub(super) struct Page {
    pub(super) shown_files: usize,
    files: Vec<GrepDetailFile>,
    counted_only_files: usize,
    counted_only_hits: usize,
    omitted_items: usize,
    remaining: usize,
    full: bool,
}

impl Page {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            shown_files: 0,
            files: Vec::new(),
            counted_only_files: 0,
            counted_only_hits: 0,
            omitted_items: 0,
            remaining: limit,
            full: false,
        }
    }

    pub(super) fn shown_file(
        &mut self,
        file: &MatchingFile<'_>,
        rounds: &[usize],
        texts: &RowTexts,
        root: &Path,
    ) {
        let Some(path) = (!self.full)
            .then(|| crate::capture::display_file_path(file.file, root))
            .flatten()
        else {
            self.omitted_items += rounds.len();
            return;
        };
        let mut body = json!({"path": path, "hits": []});
        let mut bytes = json_bytes(&body);
        let separator = usize::from(!self.files.is_empty());
        let hits = body["hits"].as_array_mut().unwrap();
        for &round in rounds {
            let hit = hit(file.matches[round], texts);
            let cost = json_bytes(&hit) + usize::from(!hits.is_empty());
            if separator + bytes + cost > self.remaining {
                self.full = true;
                self.omitted_items += rounds.len();
                return;
            }
            bytes += cost;
            hits.push(hit);
        }
        let items = hits.len();
        if items != 0 {
            self.remaining -= bytes + separator;
            self.files.push(GrepDetailFile { body, bytes, items });
        }
    }

    pub(super) fn counted_file(&mut self, file: &MatchingFile<'_>, root: &Path) {
        if !self.full {
            if let Some(path) = crate::capture::display_file_path(file.file, root) {
                let body = json!({"path": path, "count": file.matches.len()});
                let bytes = json_bytes(&body);
                let cost = bytes + usize::from(!self.files.is_empty());
                if cost <= self.remaining {
                    self.remaining -= cost;
                    self.files.push(GrepDetailFile {
                        body,
                        bytes,
                        items: 1,
                    });
                    return;
                }
                self.full = true;
            }
        }
        self.omitted_items += 1;
    }

    pub(super) fn counted_aggregate(&mut self, files: usize, hits: usize) {
        self.counted_only_files += files;
        self.counted_only_hits += hits;
    }

    pub(super) fn finish(
        self,
        folder: Option<PathBuf>,
        offset: usize,
        result: &GrepResult,
        output: &GrepPageOutput<'_>,
        scan_complete: bool,
        no_notes: bool,
    ) -> GrepFacts {
        let cut_reasons = [
            (
                offset.saturating_add(output.page.len()) < output.display_total,
                "rows",
            ),
            (output.rendered < output.page.len(), "bytes"),
            (result.truncated, "store_cap"),
            (
                result.scan_deadline_reached || result.walk_bound == Some(WalkBound::TimeBudget),
                "time_limit",
            ),
            (output.lines_truncated > 0, "line_clipped"),
        ]
        .into_iter()
        .filter_map(|(cut, reason)| cut.then_some(reason))
        .collect::<Vec<_>>();
        let complete = scan_complete && !result.truncated && !result.engine_capped;
        GrepFacts {
            folder,
            shown_files: self.shown_files,
            shown_hits: output.rendered,
            total_hits: result.total_matches,
            total_files: result.files_with_matches,
            complete,
            whole_output: complete && no_notes && output.whole_output && cut_reasons.is_empty(),
            offset,
            cut_reasons,
            files: self.files,
            counted_only_files: self.counted_only_files,
            counted_only_hits: self.counted_only_hits,
            omitted_items: self.omitted_items,
        }
    }
}

fn hit(row: &GrepMatch, texts: &RowTexts) -> Value {
    let text = texts.text(row);
    let window = texts.window(row);
    let cut = window.is_some() || line_text_was_cut(text);
    let (origin, content) = window.map_or_else(
        || {
            let end = if cut {
                text.len() - super::GREP_LINE_TRUNCATED_MARKER.len()
            } else {
                text.len()
            };
            (0, 0..end)
        },
        |window| (window.origin, window.content.clone()),
    );
    let span = span(row, text, origin, content);
    let mut hit = json!({"line": row.line, "text": text});
    if let Some(place) = &row.place {
        hit["place"] = json!(place);
    }
    if cut {
        // The apps compare a whole line with the file to notice a change.
        hit["cut"] = json!(true);
    }
    if let Some([start, end]) = span {
        hit["spans"] = json!([[start, end]]);
    } else {
        hit["spansIncomplete"] = json!(true);
    }
    hit
}

fn span(
    row: &GrepMatch,
    text: &str,
    origin: usize,
    content: std::ops::Range<usize>,
) -> Option<[usize; 2]> {
    let column = (row.column.checked_sub(1)? as usize).checked_sub(origin)?;
    // Convert the engine's column within the bounded text, never search it
    // for the match. The text at that one position may have changed on reread.
    let (byte, _) = text[content.clone()]
        .char_indices()
        .chain([(content.len(), '\0')])
        .nth(column)?;
    let start = content.start + byte;
    if row.match_full_bytes.is_some() {
        // Such a match is longer than any shown line, so it has no end here.
        return None;
    }
    let end = start.checked_add(row.match_text.len())?;
    (end <= content.end && text.get(start..end) == Some(row.match_text.as_str()))
        .then_some([start, end])
}

// For these string/integer-only entries, JSON key order does not affect the
// byte count and canonical JSON uses the same string escapes.
fn json_bytes(body: &Value) -> usize {
    serde_json::to_vec(body)
        .expect("grep detail entries serialize")
        .len()
}
