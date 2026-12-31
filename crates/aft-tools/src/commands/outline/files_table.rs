//! The table of files that `outline` shows with `files: true`.

use super::*;

pub(super) fn format_files_table(
    rows: &[OutlineTableRow],
    directory_nodes: &[OutlineDirectoryNode],
    file_entries: &[OutlineFileEntry],
    _max_bytes: usize,
) -> OutlineTable {
    #[cfg(test)]
    TABLE_RENDERS.with(|count| count.set(count.get() + 1));
    let (path_width, language_width, middle_width) =
        files_table_widths(rows, directory_nodes, file_entries);
    let mut output = String::new();
    for row in rows {
        let (path, middle, lines) =
            files_table_fields(row, directory_nodes, file_entries, language_width);
        output.push_str(&format!(
            "{path:<path_width$}  {middle:<middle_width$} {lines:>7} lines\n",
            lines = lines.as_deref().unwrap_or("unknown"),
        ));
        if let OutlineTableRow::File(id) = *row {
            if let Some(recovery) = file_entries[id].recovery {
                output.push_str(&format!("  {}\n", recovery.warning()));
            }
        }
    }
    let rendered_len = output.len() + files_table_trailer_len(rows, directory_nodes);
    OutlineTable {
        table: output,
        rendered_len,
    }
}

pub(super) fn files_table_widths(
    rows: &[OutlineTableRow],
    directory_nodes: &[OutlineDirectoryNode],
    file_entries: &[OutlineFileEntry],
) -> (usize, usize, usize) {
    let path_width = rows
        .iter()
        .map(|row| match row {
            OutlineTableRow::File(file_id) => file_entries[*file_id].path.len(),
            OutlineTableRow::Rollup(node_id) => directory_nodes[*node_id].path.len() + 1,
        })
        .max()
        .unwrap_or(0);
    let language_width = rows
        .iter()
        .filter_map(|row| match row {
            OutlineTableRow::File(file_id) => {
                let entry = &file_entries[*file_id];
                Some(
                    entry.language.len()
                        + entry
                            .document
                            .as_ref()
                            .and_then(|doc| doc.title.as_ref())
                            .map_or(0, |title| 4 + title.len()),
                )
            }
            OutlineTableRow::Rollup(_) => None,
        })
        .max()
        .unwrap_or("language".len())
        .max(8);
    let file_middle_width = language_width + 11;
    let middle_width = rows
        .iter()
        .filter_map(|row| match row {
            OutlineTableRow::File(_) => None,
            OutlineTableRow::Rollup(node_id) => {
                Some(directory_rollup_summary(&directory_nodes[*node_id].stats).len())
            }
        })
        .max()
        .unwrap_or(0)
        .max(file_middle_width);

    (path_width, language_width, middle_width)
}

pub(super) fn files_table_fields(
    row: &OutlineTableRow,
    directory_nodes: &[OutlineDirectoryNode],
    file_entries: &[OutlineFileEntry],
    language_width: usize,
) -> (String, String, Option<String>) {
    match row {
        OutlineTableRow::File(file_id) => {
            let entry = &file_entries[*file_id];
            if let Some(document) = &entry.document {
                let middle = match &document.title {
                    Some(title) => format!("{} · {title}", entry.language),
                    None => entry.language.clone(),
                };
                return (
                    entry.path.clone(),
                    middle,
                    entry.lines.map(|lines| lines.to_string()),
                );
            }
            (
                entry.path.clone(),
                format!(
                    "{:<language_width$} {:>5} syms",
                    entry.language,
                    entry
                        .symbols
                        .map_or_else(|| "-".to_string(), |count| count.to_string())
                ),
                entry
                    .lines
                    .map(|lines| lines.to_string())
                    .or_else(|| (entry.language == "binary").then(|| "-".to_string())),
            )
        }
        OutlineTableRow::Rollup(node_id) => {
            let node = &directory_nodes[*node_id];
            (
                format!("{}/", node.path.trim_end_matches('/')),
                directory_rollup_summary(&node.stats),
                (node.stats.unknown_lines == 0).then(|| node.stats.lines.to_string()),
            )
        }
    }
}

/// Rust string formatting pads by character count, but the output budget counts
/// bytes. Keep both quantities so Unicode paths make the same budget decisions.
#[cfg(test)]
pub(super) fn files_table_rendered_len(
    rows: &[OutlineTableRow],
    directory_nodes: &[OutlineDirectoryNode],
    file_entries: &[OutlineFileEntry],
) -> usize {
    let (path_width, language_width, middle_width) =
        files_table_widths(rows, directory_nodes, file_entries);
    let mut bytes = files_table_trailer_len(rows, directory_nodes);
    for row in rows {
        let (path, middle, lines) =
            files_table_fields(row, directory_nodes, file_entries, language_width);
        let lines = lines.as_deref().unwrap_or("unknown");
        bytes += path.len()
            + path_width.saturating_sub(path.chars().count())
            + middle.len()
            + middle_width.saturating_sub(middle.chars().count())
            + lines.len()
            + 7usize.saturating_sub(lines.chars().count())
            + 10;
        if let OutlineTableRow::File(id) = *row {
            bytes += file_entries[id]
                .recovery
                .map_or(0, OutlineRecovery::table_bytes);
        }
    }
    bytes
}

pub(super) fn files_table_trailer_len(
    rows: &[OutlineTableRow],
    directory_nodes: &[OutlineDirectoryNode],
) -> usize {
    let shown = rows
        .iter()
        .filter(|row| matches!(row, OutlineTableRow::File(_)))
        .count();
    let mut budget_rollup_files = 0;
    let mut budget_rollups_present = false;
    for row in rows {
        if let OutlineTableRow::Rollup(node_id) = row {
            if !directory_is_data_heavy(&directory_nodes[*node_id]) {
                budget_rollups_present = true;
                budget_rollup_files += directory_nodes[*node_id].stats.files;
            }
        }
    }

    files_table_trailer_len_counts(shown, budget_rollup_files, budget_rollups_present)
}

pub(super) fn files_table_trailer_len_counts(
    shown: usize,
    budget_rollup_files: usize,
    budget_rollups_present: bool,
) -> usize {
    if budget_rollups_present {
        let envelope = crate::list_envelope::ListEnvelope::new(
            shown,
            crate::list_envelope::Total::Exact(shown + budget_rollup_files),
            crate::list_envelope::Unit::Files,
            vec![crate::list_envelope::Reason::Budget],
            &["path"],
        );
        let trailer_len = crate::list_surfaces::outline::outline_trailer_byte_len(&envelope);
        2 + trailer_len
    } else {
        0
    }
}

pub(super) fn directory_rollup_summary(stats: &OutlineDirectoryStats) -> String {
    let file_word = if stats.files == 1 { "file" } else { "files" };
    let dir_word = if stats.dirs == 1 { "dir" } else { "dirs" };
    if stats.dirs == 0 {
        format!("{} {file_word}", stats.files)
    } else {
        format!("{} {file_word}, {} {dir_word}", stats.files, stats.dirs)
    }
}
