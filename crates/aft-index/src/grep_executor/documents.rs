pub mod rank;
mod scope;
mod visit;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aft_base::native_stat::NativeStat;
use aft_documents::{DocumentText, Format, Part, PartKind, PartSource};
use parking_lot::Mutex;
use visit::MatchEvidence;

use super::{
    empty_grep_result,
    merge::{FileOrder, GrepMerge},
    GrepParams, GrepScope, PathFilters,
};
use crate::data_layer::host::IndexHost;
use crate::document_list::{source, DocumentFilter};
use crate::large_read::{MatchTextKept, ScanLines, WholeLines};
use crate::pattern_compile::CompiledPattern;
use crate::search_index::{GrepMatch, GrepResult};

pub struct DocumentGrep {
    pub report: DocumentReport,
    matches: Accumulator,
}

impl DocumentGrep {
    pub fn needs_check(&self, path: &Path) -> bool {
        self.matches.deferred.contains_key(path)
    }

    pub fn has_deferred_matches(&self) -> bool {
        !self.matches.deferred.is_empty()
    }

    pub fn merge(&mut self, text: GrepResult, project: &Path, max_results: usize) -> GrepResult {
        let files_searched = self.matches.files_searched + self.report.filtered;
        if files_searched == 0 {
            return text;
        }
        #[cfg(feature = "test-support")]
        let started = Instant::now();
        let mut documents = empty_grep_result(text.index_status, false);
        documents.total_matches = self.matches.total;
        documents.matches = if self.has_deferred_matches() {
            self.matches.rows.values().cloned().collect()
        } else {
            std::mem::take(&mut self.matches.rows)
                .into_values()
                .collect()
        };
        documents.files_searched = files_searched;
        documents.files_with_matches = self.matches.files_with_matches;
        let mut merge = GrepMerge::new(project, max_results);
        merge.add(text);
        merge.add_ranked(documents, &self.matches.order);
        let merged = merge.finish();
        #[cfg(feature = "test-support")]
        if std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some() {
            eprintln!(
                "document_phase grep_merge_ms={:.3}",
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        merged
    }

    /// Validate every tentative file whose name or text the page would expose.
    /// A mismatch discards the old count and rows, then reads a still-regular
    /// file by the usual checked route. The caller must lay out the page again
    /// after a change, since a different file may move into the answer.
    pub fn check_page(
        &mut self,
        paths: Vec<PathBuf>,
        pattern: &CompiledPattern,
        cap: usize,
        deadline: Instant,
        mut open: impl FnMut(&Path) -> std::io::Result<Option<CheckedStat>>,
        mut read: impl FnMut(&Path) -> std::io::Result<source::ReadOutcome>,
    ) -> bool {
        let fresh = PatternMatches::new(pattern, deadline, cap);
        let mut removed = HashSet::new();
        let mut ran_out = false;
        for path in paths {
            if self.needs_check(&path) && Instant::now() >= deadline {
                ran_out = true;
                break;
            }
            let Some(saved) = self.matches.deferred.remove(&path) else {
                continue;
            };
            let checked = open(&path);
            if matches!(&checked, Ok(Some(checked)) if checked.regular_leaf && checked.stamp == saved.stamp)
            {
                continue;
            }
            self.matches.remove_count(saved.count);
            if let Ok(Some(checked)) = checked {
                // A link installed since counting is not the regular file that
                // was counted. Do not include even a match from its target.
                if checked.regular_leaf {
                    match read(&path) {
                        Ok(source::ReadOutcome {
                            answer: source::Outcome::Text(text),
                            ..
                        }) => {
                            if text.leaves_out_words() {
                                self.report.partly_searched.push(path.clone());
                            }
                            fresh.visit_ordered(
                                &path,
                                &text,
                                Some(MatchEvidence {
                                    order: FileOrder::from_stamp(&checked.stamp, false),
                                    deferred: None,
                                }),
                            );
                        }
                        Ok(source::ReadOutcome {
                            answer: source::Outcome::Failed(error),
                            ..
                        }) => {
                            self.report.failed.push((path.clone(), error.to_string()));
                        }
                        Ok(source::ReadOutcome {
                            answer: source::Outcome::Pending,
                            ..
                        }) => self.report.pending += 1,
                        Ok(source::ReadOutcome {
                            answer: source::Outcome::NotDocument,
                            ..
                        }) => {}
                        Err(error) => note_lost_read(&mut self.report, &path, &error, deadline),
                    }
                }
            } else if let Err(error) = checked {
                note_lost_read(&mut self.report, &path, &error, deadline);
            }
            removed.insert(path);
        }
        if ran_out {
            for (path, saved) in std::mem::take(&mut self.matches.deferred) {
                self.matches.remove_count(saved.count);
                self.report.pending += 1;
                removed.insert(path);
            }
        }
        if removed.is_empty() {
            return false;
        }
        self.matches
            .rows
            .retain(|(path, _), _| !removed.contains(path));
        self.matches.order.retain(|path, _| !removed.contains(path));
        let mut fresh = fresh.matches.into_inner();
        self.matches.total += fresh.total;
        self.matches.files_searched += fresh.files_searched;
        self.matches.files_with_matches += fresh.files_with_matches;
        self.matches.order.extend(fresh.order);
        self.matches.rows.append(&mut fresh.rows);
        while self.matches.rows.len() > cap {
            self.matches.rows.pop_last();
        }
        true
    }
}

/// A counted document that can't be read again leaves the answer, so the
/// answer has to say what is missing. One that is gone or closed by now is
/// treated as if the search had never met it.
fn note_lost_read(
    report: &mut DocumentReport,
    path: &Path,
    error: &std::io::Error,
    deadline: Instant,
) {
    use std::io::ErrorKind::{NotFound, PermissionDenied, TimedOut};
    if aft_base::cloud_files::is_cloud_only_error(error) {
        aft_base::cloud_files::note_omission(path);
    } else if error.kind() == TimedOut || Instant::now() >= deadline {
        report.pending += 1;
    } else if !matches!(error.kind(), NotFound | PermissionDenied) {
        crate::bounded_io::note_skipped_file(path, &error.to_string());
    }
}

#[derive(Default)]
struct Accumulator {
    total: usize,
    files_searched: usize,
    files_with_matches: usize,
    rows: BTreeMap<(PathBuf, u32), GrepMatch>,
    order: HashMap<PathBuf, FileOrder>,
    deferred: HashMap<PathBuf, DeferredMatch>,
}

struct DeferredMatch {
    stamp: NativeStat,
    count: usize,
}

impl Accumulator {
    fn remove_count(&mut self, count: usize) {
        self.total -= count;
        self.files_searched -= 1;
        self.files_with_matches -= 1;
    }
}

pub use scope::PictureSelection;
pub use scope::{is_plain, Omitted};
pub use visit::{scan, scan_with_notes, CheckedStat, DocumentReport, FilterDecision, PictureRead};

/// A grep matcher that shares the original-file access check and text read
/// with passage ranking.
pub struct PatternMatches<'a> {
    pattern: std::borrow::Cow<'a, CompiledPattern>,
    required: Vec<usize>,
    deadline: Instant,
    cap: usize,
    matches: Mutex<Accumulator>,
}

impl<'a> PatternMatches<'a> {
    pub fn new(pattern: &'a CompiledPattern, deadline: Instant, cap: usize) -> Self {
        let pattern = scope::nfc_pattern(pattern);
        let required = crate::document_list::trigrams::for_pattern(&pattern);
        Self {
            pattern,
            required,
            deadline,
            cap,
            matches: Mutex::default(),
        }
    }

    pub fn may_match(&self, identity: DocumentFilter<'_>) -> bool {
        identity.may_match(&self.required)
    }

    pub fn visit(&self, path: &Path, text: &DocumentText) {
        self.visit_ordered(path, text, None);
    }

    fn visit_ordered(&self, path: &Path, text: &DocumentText, evidence: Option<MatchEvidence<'_>>) {
        let count = match_document(
            path,
            &text.text,
            &text.parts,
            Some(text.format),
            &self.pattern,
            self.cap,
            self.deadline,
            &self.matches,
        );
        self.note_counts(count, path, evidence);
    }

    pub fn visit_note(&self, path: &Path, text: &str) {
        let count = match_document(
            path,
            text,
            &[],
            None,
            &self.pattern,
            self.cap,
            self.deadline,
            &self.matches,
        );
        self.note_counts(count, path, None);
    }

    fn note_counts(&self, count: usize, path: &Path, evidence: Option<MatchEvidence<'_>>) {
        let mut matches = self.matches.lock();
        matches.total += count;
        matches.files_searched += 1;
        matches.files_with_matches += usize::from(count > 0);
        if let Some(evidence) = evidence.filter(|_| count > 0) {
            matches.order.insert(path.to_path_buf(), evidence.order);
            if let Some(stamp) = evidence.deferred {
                matches.deferred.insert(
                    path.to_path_buf(),
                    DeferredMatch {
                        stamp: stamp.clone(),
                        count,
                    },
                );
            }
        }
    }

    pub fn into_rows(self) -> (Vec<GrepMatch>, usize, usize) {
        let matches = self.matches.into_inner();
        (
            matches.rows.into_values().collect(),
            matches.total,
            matches.files_searched,
        )
    }
}

/// Document lookups are independent of the text index. Cached text matching and
/// preparation of uncached emails run in parallel; extraction uses one reader.
pub fn search(
    ctx: &impl IndexHost,
    scope: &mut GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    pictures: &PictureSelection,
    pattern: &CompiledPattern,
    deadline: Instant,
    probe: impl Fn(&Path, Instant) -> std::io::Result<Option<aft_base::native_stat::NativeStat>> + Sync,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<CheckedStat>> + Sync,
    read: impl Fn(
            &Path,
            &Path,
            Instant,
            bool,
            Option<&source::SearchBatch>,
            Option<PictureRead<'_>>,
        ) -> std::io::Result<source::ReadOutcome>
        + Sync,
) -> Option<DocumentGrep> {
    let matches = PatternMatches::new(pattern, deadline, params.max_results);
    let report = visit::scan_documents(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        pictures,
        deadline,
        true,
        probe,
        open,
        read,
        |_, identity| {
            if matches.may_match(identity) {
                FilterDecision::Read
            } else {
                FilterDecision::Reject(Default::default())
            }
        },
        |path, text, order| matches.visit_ordered(path, text, order),
        None::<fn(&Path, &str)>,
        true,
    )?;
    Some(DocumentGrep {
        report,
        matches: matches.matches.into_inner(),
    })
}

fn match_document(
    file: &Path,
    text: &str,
    parts: &[Part],
    format: Option<Format>,
    pattern: &CompiledPattern,
    cap: usize,
    deadline: Instant,
    matches: &Mutex<Accumulator>,
) -> usize {
    let mut lines = WholeLines::fallback(text.as_bytes());
    let mut count = 0;
    let mut next = 0;
    let mut visit = |start, end, authored_marker: bool| {
        if !authored_marker && start < next {
            return true;
        }
        let (line, column, line_text, next_line) = lines.line_details(start);
        next = next_line.max(start + 1);
        let after = parts.partition_point(|part| part.first_line <= line);
        let previous = &parts[..after];
        if !authored_marker
            && previous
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
        let place =
            format.map(|format| place(format, previous, original_line, start - line_start, &lines));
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
                place,
            },
        );
        true
    };
    let stop = || Instant::now() >= deadline;
    find_matches(pattern, text.as_bytes(), stop, |start, end| {
        visit(start, end, false)
    });
    if matches!(
        format,
        Some(Format::Excel | Format::OldExcel | Format::OpenSheet | Format::Epub)
    ) {
        // Match authored names on their own so generated words, punctuation
        // and spacing cannot supply any part of the match.
        let mut lines = text.lines();
        let mut previous = 0;
        for part in parts
            .iter()
            .filter(|part| matches!(part.kind, PartKind::Sheet | PartKind::Chapter))
        {
            if stop() || part.first_line <= previous {
                break;
            }
            let Some(line) = lines.nth((part.first_line - previous - 1) as usize) else {
                break;
            };
            previous = part.first_line;
            if let Some(label) = part.marker_label(line) {
                let at = label.as_ptr() as usize - text.as_ptr() as usize;
                find_matches(pattern, label.as_bytes(), stop, |start, end| {
                    visit(at + start, at + end, true);
                    false
                });
            }
        }
    }
    count
}

fn find_matches(
    pattern: &CompiledPattern,
    text: &[u8],
    stop: impl FnMut() -> bool,
    visit: impl FnMut(usize, usize) -> bool,
) {
    match pattern {
        CompiledPattern::Literal(literal) => literal.for_each_text_match(text, None, stop, visit),
        CompiledPattern::Regex { compiled, .. } => {
            compiled.for_each_text_match(text, None, stop, visit)
        }
    };
}

fn place(
    format: Format,
    parts: &[Part],
    line: &str,
    byte: usize,
    lines: &WholeLines<'_>,
) -> String {
    if format == Format::Word {
        // Header/footer paragraphs can themselves have heading styles. Their
        // XML part still supplies the location, not the body heading hierarchy.
        if let Some(part) = parts
            .iter()
            .rev()
            .find(|part| matches!(part.kind, PartKind::Header | PartKind::Footer))
        {
            return part.label.clone();
        }
    }
    let kind = match format {
        Format::Word | Format::OpenText => PartKind::Heading,
        Format::Excel | Format::OldExcel | Format::OpenSheet => PartKind::Sheet,
        Format::PowerPoint | Format::OpenPresentation => PartKind::Slide,
        Format::Pdf | Format::Jpeg | Format::Png | Format::Webp | Format::Tiff => PartKind::Page,
        #[cfg(target_os = "macos")]
        Format::Heic => PartKind::Page,
        Format::Epub => PartKind::Chapter,
        Format::Email | Format::Mailbox => PartKind::Message,
        Format::Unsupported(_) => return "document".into(),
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
    if part.source == Some(PartSource::Scan) && !(format.is_picture() && label == "photo") {
        format!("{label}, scan")
    } else {
        label
    }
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
            Path::new(if text.format == Format::Pdf {
                "receipt.pdf"
            } else {
                "Budget.xlsx"
            }),
            &text.text,
            &text.parts,
            Some(text.format),
            &scope::nfc_pattern(&pattern),
            100,
            Instant::now() + std::time::Duration::from_secs(5),
            &matches,
        );
        matches.into_inner().rows.into_values().collect()
    }

    #[test]
    fn document_grep_reports_the_matching_sheet_cell_and_a_sheet_by_its_name() {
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
        let named = grep("Budget", &text);
        assert_eq!(named.len(), 1, "{named:?}");
        assert_eq!(named[0].line, 1);
        assert_eq!(named[0].place.as_deref(), Some("Budget"));
        // Only the name counts, not the words that AFT puts around it.
        assert!(grep("sheet", &text).is_empty());
        for pattern in ["Für", "Fu\u{308}r", "Für \\| Für"] {
            let rows = grep(pattern, &text);
            assert_eq!(rows.len(), 1, "{pattern}: {rows:?}");
            assert_eq!(rows[0].line, 4);
            assert_eq!(rows[0].place.as_deref(), Some("Budget!AC12"));
        }
    }

    #[test]
    fn document_scan_words_have_the_same_place_in_grep_and_search() {
        let mut builder = TextBuilder::new(4096);
        builder.begin(
            PartKind::Page,
            "page 4",
            None,
            1,
            Locator::Page { number: 4 },
        );
        builder.line("Alder lanterns 7352");
        builder.begin(
            PartKind::Page,
            "page 5",
            None,
            1,
            Locator::Page { number: 5 },
        );
        builder.line("Timber rails 2436");
        let mut document = builder.finish(Format::Pdf, None);
        document.parts[0].source = Some(PartSource::Scan);
        for (word, expected) in [("lanterns", "page 4, scan"), ("rails", "page 5")] {
            let rows = grep(word, &document);
            let query = rank::Query::new(word);
            let hits = query
                .scan(
                    Path::new("receipt.pdf"),
                    &document,
                    Instant::now() + std::time::Duration::from_secs(5),
                )
                .ranked();
            assert_eq!(rows.len(), 1);
            assert_eq!(hits.len(), 1);
            assert_eq!(rows[0].place.as_deref(), Some(expected));
            assert_eq!(hits[0].place, expected);
            assert_eq!(hits[0].first_line, rows[0].line as u32);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn page_model_grep_finds_literal_punctuation_in_a_saved_table() {
        use aft_documents::{
            page_model::{self, Block, Kind, Reading, Rect, SavedPage, SimplePage},
            DocumentReader, GapKind,
        };
        use aft_store::ContentKey;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let content = ContentKey::of(b"invented scanned form");
        let mut builder = TextBuilder::new(4096);
        builder.begin(
            PartKind::Page,
            "page 4",
            None,
            1,
            Locator::Page { number: 4 },
        );
        builder.gap(GapKind::PageWithoutText, Some("page 4".into()), 1);
        let base = Arc::new(builder.finish(Format::Pdf, None));
        let reader = DocumentReader::global();
        reader.keep_simple_page_for_test(dir.path(), content, 4, "First reading".into(), &base);
        let block = Block {
            kind: Kind::Table,
            rect: Rect([0, 0, 10, 10]),
            order: 0,
            score: 0.9,
        };
        let simple = SimplePage {
            turns: 0,
            unknown_letters: false,
            lines: vec![("First reading".into(), [0.1, 0.1, 0.8, 0.8])],
        };
        let word = "Müller_INV&[<Söhne>]";
        let joined = page_model::join(
            &simple,
            (10, 10),
            &[Reading {
                block,
                text: "<table><tr><td>Müller_INV&amp;[&lt;Söhne&gt;]</td></tr></table>".into(),
            }],
        );
        assert!(grep(
            &regex::escape(word),
            &reader.with_saved_scans(dir.path(), content, Arc::clone(&base))
        )
        .is_empty());
        reader.keep_model_page(
            dir.path(),
            content,
            4,
            SavedPage {
                fingerprint: "fake-form-model".into(),
                blocks_version: page_model::BLOCKS_VERSION,
                whole: false,
                rendered: joined.map(|joined| joined.text),
                blocks: vec![block.rect],
            },
            &base,
        );
        let saved = reader.with_saved_scans(dir.path(), content, base);
        let rows = grep(&regex::escape(word), &saved);
        assert_eq!(
            rows.len(),
            1,
            "literal cell spelling was lost: {}",
            saved.text
        );
        assert_eq!(rows[0].place.as_deref(), Some("page 4, scan"));
    }
}

#[cfg(test)]
mod page_check_tests {
    use super::*;
    use crate::pattern_compile::{compile, CompileOpts, CompileResult};
    use std::io::{Error, ErrorKind};

    fn counted(path: &Path, pattern: &CompiledPattern, deadline: Instant) -> DocumentGrep {
        let mail = b"Subject: Invoice\n\nbacklogitem\n";
        let text = aft_documents::read(Format::Email, mail, &Default::default()).unwrap();
        std::fs::write(path, mail).unwrap();
        let stamp = NativeStat::read(path).unwrap();
        let matches = PatternMatches::new(pattern, deadline, 10);
        matches.visit_ordered(
            path,
            &text,
            Some(MatchEvidence {
                order: FileOrder::from_stamp(&stamp, true),
                deferred: Some(&stamp),
            }),
        );
        let result = DocumentGrep {
            matches: matches.matches.into_inner(),
            report: DocumentReport::default(),
        };
        assert_eq!(result.matches.total, 1);
        result
    }

    #[test]
    fn a_counted_document_whose_second_read_fails_is_reported_as_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mail.eml");
        let CompileResult::Ok(pattern) = compile("backlogitem", CompileOpts::default()) else {
            panic!("pattern");
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(600);
        for (kind, pending) in [(ErrorKind::TimedOut, 1), (ErrorKind::NotFound, 0)] {
            let mut result = counted(&path, &pattern, deadline);
            std::fs::write(&path, b"Subject: Changed meanwhile\n\nbacklogitem again\n").unwrap();
            let now = NativeStat::read(&path).unwrap();
            let changed = result.check_page(
                vec![path.clone()],
                &pattern,
                10,
                deadline,
                |_| {
                    Ok(Some(CheckedStat {
                        stamp: now.clone(),
                        regular_leaf: true,
                    }))
                },
                |_| Err(Error::from(kind)),
            );
            assert!(changed, "{kind:?}");
            assert_eq!(result.matches.total, 0, "{kind:?}");
            assert_eq!(result.report.pending, pending, "{kind:?}");
        }
    }
}
