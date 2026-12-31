mod scope;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aft_documents::{DocumentText, Format, Part, PartKind};
use parking_lot::Mutex;
use rayon::prelude::*;

use super::{empty_grep_result, merge::GrepMerge, GrepParams, GrepScope, PathFilters};
use crate::data_layer::host::IndexHost;
use crate::document_list::{source, DocumentList};
use crate::large_read::{MatchTextKept, ScanLines, WholeLines};
use crate::pattern_compile::CompiledPattern;
use crate::search_index::{GrepMatch, GrepResult};

pub struct DocumentGrep {
    pub handled_paths: HashSet<PathBuf>,
    pub pending: usize,
    pub excess: usize,
    pub failed: Vec<(PathBuf, String)>,
    /// Searched, but words of them are missing in the text: a scanned page, or
    /// the rows of a very long sheet.
    pub partly_searched: Vec<PathBuf>,
    pub incomplete_walk: bool,
    matches: Accumulator,
}

impl DocumentGrep {
    pub fn merge(&mut self, text: GrepResult, project: &Path, max_results: usize) -> GrepResult {
        if self.matches.files_searched == 0 {
            return text;
        }
        let mut documents = empty_grep_result(text.index_status, false);
        documents.total_matches = self.matches.total;
        documents.matches = std::mem::take(&mut self.matches.rows)
            .into_values()
            .collect();
        documents.files_searched = self.matches.files_searched;
        documents.files_with_matches = self.matches.files_with_matches;
        let mut merge = GrepMerge::new(project, max_results);
        merge.add(text);
        merge.add(documents);
        merge.finish()
    }
}

#[derive(Default)]
struct Accumulator {
    total: usize,
    files_searched: usize,
    files_with_matches: usize,
    rows: BTreeMap<(PathBuf, u32), GrepMatch>,
}

pub use scope::omitted;

/// Document lookups are independent of text postings. Cached text is matched
/// in parallel; cache misses are extracted one at a time, newest first.
pub fn search(
    ctx: &impl IndexHost,
    scope: &GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    pattern: &CompiledPattern,
    deadline: Instant,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<aft_base::native_stat::NativeStat>> + Sync,
    read: impl Fn(&Path, &Path, Instant) -> std::io::Result<source::Outcome>,
) -> Option<DocumentGrep> {
    let candidates = scope::candidates(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        deadline,
    )?;
    let canonical_root = ctx
        .canonical_cache_root_opt()
        .unwrap_or_else(|| project.to_path_buf());
    let cache = ctx.cache_dir();
    let list = DocumentList::load(&cache, &canonical_root);
    let pattern = scope::nfc_pattern(pattern);
    let required = crate::document_list::trigrams::for_pattern(&pattern);
    let io = crate::bounded_io::capture();
    let fence = crate::data_layer::read_fence::capture();
    let matches = Mutex::new(Accumulator::default());
    let cancellation = crate::executor::current_job_cancellation();
    let stopped = || {
        Instant::now() >= deadline
            || crate::search_index::cancelled(cancellation.as_ref()).is_some()
    };
    let warm: Vec<_> = candidates
        .files
        .par_iter()
        .map(|candidate| {
            let _io = crate::bounded_io::enter(io.clone());
            crate::data_layer::read_fence::inherit(fence.clone(), || {
                if stopped() {
                    return Lookup::Outcome(source::Outcome::Pending);
                }
                let path = &candidate.path;
                let stamp = match open(path, deadline) {
                    Ok(stamp) => stamp,
                    Err(error) => return Lookup::Error(error),
                };
                let identity = path
                    .strip_prefix(&canonical_root)
                    .ok()
                    .zip(stamp.as_ref())
                    .and_then(|(relative, stamp)| list.known(relative, stamp));
                if let Some(identity) = identity.filter(|known| !known.may_match(&required)) {
                    matches.lock().files_searched += 1;
                    return Lookup::Searched {
                        leaves_out_words: identity.leaves_out_words(),
                    };
                }
                let known = identity.and_then(|identity| source::known(&cache, identity));
                match known {
                    Some(answer) => looked_up(
                        answer,
                        path,
                        &pattern,
                        params.max_results,
                        deadline,
                        &matches,
                    ),
                    None => Lookup::Cold,
                }
            })
        })
        .collect();
    let mut result = DocumentGrep {
        handled_paths: HashSet::new(),
        pending: 0,
        excess: candidates.excess,
        failed: Vec::new(),
        partly_searched: Vec::new(),
        incomplete_walk: candidates.incomplete,
        matches: Accumulator::default(),
    };
    for (candidate, lookup) in candidates.files.into_iter().zip(warm) {
        let path = candidate.path;
        let lookup = match lookup {
            Lookup::Cold if stopped() => Lookup::Outcome(source::Outcome::Pending),
            Lookup::Cold => match read(&path, &cache, deadline) {
                Ok(answer) => looked_up(
                    answer,
                    &path,
                    &pattern,
                    params.max_results,
                    deadline,
                    &matches,
                ),
                Err(error) => Lookup::Error(error),
            },
            other => other,
        };
        match lookup {
            Lookup::Outcome(source::Outcome::NotDocument) => continue,
            Lookup::Outcome(source::Outcome::Failed(error)) => {
                result.failed.push((path.clone(), error.to_string()))
            }
            Lookup::Outcome(source::Outcome::Pending) => result.pending += 1,
            Lookup::Searched {
                leaves_out_words: true,
            } => result.partly_searched.push(path.clone()),
            Lookup::Outcome(source::Outcome::Text(_)) | Lookup::Searched { .. } => {}
            Lookup::Error(error) => {
                if aft_base::cloud_files::is_cloud_only_error(&error) {
                    aft_base::cloud_files::note_omission(&path);
                } else if error.kind() == std::io::ErrorKind::TimedOut || stopped() {
                    result.pending += 1;
                } else {
                    crate::bounded_io::note_skipped_file(&path, &error.to_string());
                }
            }
            Lookup::Cold => unreachable!(),
        }
        result.handled_paths.insert(path);
    }
    result.matches = matches.into_inner();
    Some(result)
}

enum Lookup {
    Cold,
    Error(std::io::Error),
    Outcome(source::Outcome),
    Searched { leaves_out_words: bool },
}

fn looked_up(
    answer: source::Outcome,
    path: &Path,
    pattern: &CompiledPattern,
    cap: usize,
    deadline: Instant,
    matches: &Mutex<Accumulator>,
) -> Lookup {
    match answer {
        source::Outcome::Text(text) => {
            let count = match_document(path, &text, pattern, cap, deadline, matches);
            let mut matches = matches.lock();
            matches.total += count;
            matches.files_searched += 1;
            matches.files_with_matches += usize::from(count > 0);
            if Instant::now() >= deadline {
                Lookup::Outcome(source::Outcome::Pending)
            } else {
                Lookup::Searched {
                    leaves_out_words: text.leaves_out_words(),
                }
            }
        }
        other => Lookup::Outcome(other),
    }
}

fn match_document(
    file: &Path,
    document: &DocumentText,
    pattern: &CompiledPattern,
    cap: usize,
    deadline: Instant,
    matches: &Mutex<Accumulator>,
) -> usize {
    let text = &document.text;
    let mut lines = WholeLines::fallback(text.as_bytes());
    let mut count = 0;
    let mut next = 0;
    let visit = |start, end| {
        if start < next {
            return true;
        }
        let (line, column, line_text, next_line) = lines.line_details(start);
        next = next_line.max(start + 1);
        let after = document
            .parts
            .partition_point(|part| part.first_line <= line);
        let previous = &document.parts[..after];
        if previous
            .iter()
            .rev()
            .take_while(|part| part.first_line == line)
            .any(|part| part.kind != PartKind::Heading)
        {
            return true;
        }
        count += 1;
        let mut matches = matches.lock();
        if matches.rows.len() >= cap {
            if matches
                .rows
                .last_key_value()
                .is_none_or(|((last_file, last_line), _)| {
                    (file, line) >= (last_file.as_path(), *last_line)
                })
            {
                return true;
            }
            matches.rows.pop_last();
        }
        let line_start =
            memchr::memrchr(b'\n', &text.as_bytes()[..start]).map_or(0, |offset| offset + 1);
        let original_line = text
            .get(line_start..next_line)
            .unwrap_or_default()
            .trim_end_matches('\n');
        let place = place(
            document.format,
            previous,
            original_line,
            start - line_start,
            &lines,
        );
        let (match_text, match_full_bytes) = lines.kept_match(start, end, MatchTextKept::Printed);
        matches.rows.insert(
            (file.to_path_buf(), line),
            GrepMatch {
                file: file.to_path_buf(),
                line,
                column,
                line_text,
                match_text,
                match_full_bytes,
                place: Some(place),
            },
        );
        true
    };
    let stop = || Instant::now() >= deadline;
    match pattern {
        CompiledPattern::Literal(literal) => {
            literal.for_each_text_match(text.as_bytes(), None, stop, visit)
        }
        CompiledPattern::Regex { compiled, .. } => {
            compiled.for_each_text_match(text.as_bytes(), None, stop, visit)
        }
    };
    count
}

fn place(
    format: Format,
    parts: &[Part],
    line: &str,
    byte: usize,
    lines: &WholeLines<'_>,
) -> String {
    let kind = match format {
        Format::Word => PartKind::Heading,
        Format::Excel | Format::OldExcel | Format::OpenSheet => PartKind::Sheet,
        Format::PowerPoint => PartKind::Slide,
        Format::Pdf => PartKind::Page,
        Format::Epub => PartKind::Chapter,
        Format::Email | Format::Mailbox => PartKind::Message,
    };
    let Some(part) = parts.iter().rev().find(|part| part.kind == kind) else {
        return "document".into();
    };
    let label_limit = 160;
    let label = if part.label.len() > label_limit {
        format!(
            "{}…",
            &part.label[..part.label.floor_char_boundary(label_limit)]
        )
    } else {
        part.label.clone()
    }
    .replace(['\r', '\n'], " ");
    if kind == PartKind::Sheet {
        if let Some((column, row)) = lines
            .line_at(part.first_line + 1)
            .and_then(|header| std::str::from_utf8(header).ok())
            .and_then(|header| sheet_cell(header, line, byte))
        {
            return format!("{label}!{column}{row}");
        }
    }
    label
}

fn sheet_cell<'a>(header: &'a str, line: &str, byte: usize) -> Option<(&'a str, u32)> {
    if !line.starts_with('|') {
        return None;
    }
    let mut bars = cell_bars(line);
    bars.next()?;
    let row_end = bars.next()?;
    let row = line[1..row_end].trim().parse().ok()?;
    if byte <= row_end {
        return None;
    }
    let offset = bars.take_while(|&bar| bar < byte).count();
    // The source may have sparse columns; the displayed header names each
    // actual column instead of implying a contiguous range from the first one.
    let mut borders = cell_bars(header).skip(1 + offset);
    let start = borders.next()?;
    let end = borders.next()?;
    Some((header[start + 1..end].trim(), row))
}

fn cell_bars(row: &str) -> impl Iterator<Item = usize> + '_ {
    memchr::memchr_iter(b'|', row.as_bytes()).filter(|&bar| {
        row.as_bytes()[..bar]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count()
            % 2
            == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_documents::{Locator, TextBuilder};

    fn grep(pattern: &str, text: &DocumentText) -> Vec<GrepMatch> {
        use crate::pattern_compile::{compile, CompileOpts, CompileResult};
        let CompileResult::Ok(pattern) = compile(pattern, CompileOpts::default()) else {
            panic!("bad fixture pattern")
        };
        let matches = Mutex::new(Accumulator::default());
        match_document(
            Path::new("Budget.xlsx"),
            text,
            &scope::nfc_pattern(&pattern),
            100,
            Instant::now() + std::time::Duration::from_secs(5),
            &matches,
        );
        matches.into_inner().rows.into_values().collect()
    }

    #[test]
    fn document_grep_reports_the_matching_sheet_cell_and_never_its_marker() {
        let mut builder = TextBuilder::new(4096);
        builder.begin(
            PartKind::Sheet,
            "Budget",
            Some("Z12:AB12"),
            1,
            Locator::Sheet {
                name: "Budget".into(),
                first_row: 12,
                first_column: 26,
            },
        );
        builder.line("| Row | Z | AC | AD |");
        builder.line("|---|---|---|---|");
        builder.line("| 12 | Water \\| power | Fu\u{308}r | Für |");
        let text = builder.finish(Format::Excel, None);
        assert!(grep("Budget", &text).is_empty());
        for pattern in ["Für", "Fu\u{308}r", "Für \\| Für"] {
            let rows = grep(pattern, &text);
            assert_eq!(rows.len(), 1, "{pattern}: {rows:?}");
            assert_eq!(rows[0].line, 4);
            assert_eq!(rows[0].place.as_deref(), Some("Budget!AC12"));
        }
    }
}
