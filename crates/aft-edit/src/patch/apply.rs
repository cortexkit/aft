//! Apply parsed update chunks to file content.
//!
//! This ports `applyUpdateChunks` and its diagnostics from
//! `packages/opencode-plugin/src/patch-parser.ts`.

use aft_base::line_changes::{LineChange, LineChanges};

use crate::edit::LineEnding;
use crate::fuzzy_match::{content_spans, ignored_by_pass, FuzzyMatch, ReindentPlan};
use crate::patch::matcher::{
    find_nearest_miss, seek_sequence_tiered, seek_sequence_tiered_checked, MatchTier, NearestMiss,
    NearestMissSearch, SequenceMatch, NEAREST_MISS_MAX_FILE_BYTES,
};
use crate::patch::parser::UpdateFileChunk;

const NEAREST_MISS_RENDER_LINES: usize = 20;

/// Return only the matched line index for diagnostics that do not need the full tiered match details.
pub fn seek_sequence(
    lines: &[&str],
    pattern: &[&str],
    start_index: usize,
    eof: bool,
) -> Option<usize> {
    seek_sequence_tiered(lines, pattern, start_index, eof)
        .map(|sequence_match| sequence_match.found)
}

#[cfg(test)]
thread_local! {
    static FILE_LINE_REF_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn line_refs(lines: &[String]) -> Vec<&str> {
    #[cfg(test)]
    FILE_LINE_REF_BUILDS.with(|count| count.set(count.get() + 1));
    lines.iter().map(String::as_str).collect()
}

fn seek_sequence_tiered_strings(
    lines: &[&str],
    pattern: &[String],
    start_index: usize,
    eof: bool,
) -> Result<Option<SequenceMatch>, &'static str> {
    let pattern_refs: Vec<&str> = pattern.iter().map(String::as_str).collect();
    seek_sequence_tiered_checked(lines, &pattern_refs, start_index, eof)
}

fn seek_sequence_strings(
    lines: &[&str],
    pattern: &[String],
    start_index: usize,
    eof: bool,
) -> Option<usize> {
    let pattern_refs: Vec<&str> = pattern.iter().map(String::as_str).collect();
    seek_sequence(lines, &pattern_refs, start_index, eof)
}

fn inline_code(value: &str) -> String {
    format!("`{}`", value.replace('`', "\\`"))
}

fn render_found_nearest_miss(lines: &[&str], pattern: &[&str], nearest: NearestMiss) -> String {
    let start_line = nearest.start + 1;
    let end_line = nearest.end;
    let mut rendered = format!(
        "Nearest miss at lines {start_line}-{end_line} (matched {}/{} context lines):",
        nearest.matched_lines,
        pattern.len()
    );
    let line_number_width = end_line.to_string().len();
    let available_lines = nearest.end.saturating_sub(nearest.start);
    for (offset, line) in lines[nearest.start..nearest.end]
        .iter()
        .take(NEAREST_MISS_RENDER_LINES)
        .enumerate()
    {
        let line_number = nearest.start + offset + 1;
        rendered.push_str(&format!(
            "\n  {line_number:>line_number_width$} | {line}",
            line_number_width = line_number_width
        ));
    }
    if available_lines > NEAREST_MISS_RENDER_LINES {
        rendered.push_str(&format!(
            "\n  ... ({} more candidate lines truncated)",
            available_lines - NEAREST_MISS_RENDER_LINES
        ));
    }

    if nearest.first_divergence < pattern.len() {
        let wanted_line = pattern[nearest.first_divergence];
        let file_line_number = nearest.start + nearest.first_divergence + 1;
        let actual_line = lines
            .get(nearest.start + nearest.first_divergence)
            .copied()
            .unwrap_or("<EOF>");
        rendered.push_str(&format!(
            "\nFirst divergence: wanted line {} {} vs file line {file_line_number} {}",
            nearest.first_divergence + 1,
            inline_code(wanted_line),
            inline_code(actual_line)
        ));
    } else {
        rendered.push_str(
            "\nFirst divergence: none within the candidate window; the hunk placement constraint did not match.",
        );
    }

    rendered
}

fn render_nearest_miss(
    lines: &[&str],
    pattern: &[&str],
    file_size_bytes: usize,
    nearest: NearestMissSearch,
) -> String {
    match nearest {
        NearestMissSearch::Found(nearest) => render_found_nearest_miss(lines, pattern, nearest),
        NearestMissSearch::NoSimilarRegion => "Nearest miss: no similar region found.".to_owned(),
        NearestMissSearch::SkippedLargeFile => format!(
            "Nearest miss skipped: file is {file_size_bytes} bytes, above the {} MiB diagnostic limit.",
            NEAREST_MISS_MAX_FILE_BYTES / (1024 * 1024)
        ),
    }
}

#[doc(hidden)]
pub enum PatchMiss<'a> {
    Context(&'a str),
    ExpectedLines {
        expected: &'a [String],
        nearest: Option<(usize, &'a [&'a str])>,
    },
}

/// Apply parsed update chunks to original file content, returning the patched text or an error string.
pub fn apply_update_chunks(
    original_content: &str,
    file_path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, String> {
    apply_update_chunks_reporting(original_content, file_path, chunks, |_, _| {})
        .map(|patched| patched.content)
}

/// A patched file's text, and what to tell the agent about hunks whose lines
/// were found only by ignoring some difference.
#[doc(hidden)]
#[derive(Debug)]
pub struct PatchedText {
    pub content: String,
    pub line_changes: Vec<LineChange>,
    /// One reply line per kind of loose match, naming its hunks' lines in the
    /// patched text. Empty when every hunk matched exactly.
    pub loose_match_notices: Vec<String>,
}

/// What happened to the lines a loosely matched hunk adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AddedLines {
    /// Nothing to say: the hunk adds no text, or its indentation fits.
    Unremarkable,
    Reindented,
    /// The patch and the file indent these lines differently and no single
    /// prefix explains it, so they were written as the patch has them.
    AsWritten,
}

fn tier_pass(tier: MatchTier) -> u8 {
    match tier {
        MatchTier::Exact => 1,
        MatchTier::Rstrip => 2,
        MatchTier::Trim | MatchTier::Indent => 3,
        MatchTier::Unicode => 4,
        MatchTier::Reflow => 5,
    }
}

fn loose_match_notice(pass: u8, added: AddedLines, lines: &[usize]) -> Option<String> {
    let ignored = ignored_by_pass(pass)?;
    let listed = lines.iter().map(usize::to_string).collect::<Vec<_>>();
    let (hunks, its) = if lines.len() == 1 {
        (format!("The hunk at line {}", listed[0]), "its")
    } else {
        (format!("The hunks at lines {}", listed.join(", ")), "their")
    };
    let outcome = match added {
        AddedLines::Unremarkable => String::new(),
        AddedLines::Reindented => {
            format!("; {its} added lines were re-indented to match the file")
        }
        AddedLines::AsWritten => {
            format!("; {its} added lines keep the patch's indentation, so check them")
        }
    };
    Some(format!(
        "{hunks} matched only after ignoring {ignored}{outcome}."
    ))
}

/// The lines to write for a loosely matched hunk. The patch only quotes
/// context lines to say where it applies, so the file keeps its own text for
/// them. Added lines move by the same rule `edit` uses, when the patch's
/// indentation differs from the file's by one clear prefix.
fn loose_replacement(
    lines: &[&str],
    file_path: &str,
    pattern: &[String],
    new_lines: Vec<String>,
    context: &[(usize, usize)],
    sequence_match: SequenceMatch,
) -> (Vec<String>, AddedLines, Vec<(usize, usize)>) {
    let window = &lines[sequence_match.found..sequence_match.found + sequence_match.line_count];
    // Drop pairs for a trailing blank line the caller removed from the hunk.
    let context: Vec<(usize, usize)> = context
        .iter()
        .copied()
        .filter(|&(old, new)| old < pattern.len() && new < new_lines.len())
        .collect();

    let source = lines.join("\n");
    let byte_start: usize = lines[..sequence_match.found]
        .iter()
        .map(|line| line.len() + 1)
        .sum();
    let byte_len = window.iter().map(|line| line.len() + 1).sum::<usize>() - 1;
    let matches = [FuzzyMatch {
        byte_start,
        byte_len,
        pass: tier_pass(sequence_match.tier),
    }];
    let needle = pattern.join("\n");
    let replacement = new_lines.join("\n");
    let plan = ReindentPlan::new(
        &source,
        &needle,
        &replacement,
        Some(std::path::Path::new(file_path)),
        &matches,
    );
    let (shifted, outcome) = match plan.whole_line_replacement(0) {
        Ok((text, true)) if !new_lines.is_empty() => (
            text.split('\n').map(str::to_owned).collect(),
            AddedLines::Reindented,
        ),
        Ok(_) => (new_lines, AddedLines::Unremarkable),
        // Tabs against spaces, uneven differences, or text that may belong to
        // a multi-line string. `edit` refuses these; a patch still applies
        // with its lines as written.
        Err(_) => (new_lines, AddedLines::AsWritten),
    };
    let mut old_line_of = vec![None; shifted.len()];
    for &(old, new) in &context {
        old_line_of[new] = Some(old);
    }
    let adds_text = shifted
        .iter()
        .zip(&old_line_of)
        .any(|(line, old)| old.is_none() && !line.trim().is_empty());
    let outcome = if adds_text {
        outcome
    } else {
        AddedLines::Unremarkable
    };

    let (segment, context) = if sequence_match.tier == MatchTier::Reflow {
        keep_reflowed_context(window, pattern, shifted, &old_line_of)
    } else {
        let mut segment = shifted;
        for &(old, new) in &context {
            segment[new] = window[old].to_owned();
        }
        (segment, context)
    };
    (segment, outcome, context)
}

/// Put the file's own lines back for context in a reflowed hunk. The file
/// wraps its lines differently there, so a run of context lines can be kept
/// only when it starts and ends where file lines do. A context line that
/// shares a file line with changed text keeps the patch's form.
fn keep_reflowed_context(
    window: &[&str],
    pattern: &[String],
    new_lines: Vec<String>,
    old_line_of: &[Option<usize>],
) -> (Vec<String>, Vec<(usize, usize)>) {
    let file_spans = content_spans(window.iter().copied());
    let mut pattern_spans = vec![None; pattern.len()];
    for span in content_spans(pattern.iter().map(String::as_str)) {
        pattern_spans[span.line] = Some(span);
    }
    let mut result = Vec::with_capacity(new_lines.len());
    let mut anchors = Vec::new();
    let mut new = 0;
    while new < new_lines.len() {
        let kept = old_line_of[new].and_then(|old| {
            let start = pattern_spans[old]?.start;
            let first = file_spans
                .binary_search_by_key(&start, |span| span.start)
                .ok()?;
            // The longest run of context from here that ends where a file line ends.
            (0..)
                .take_while(|&step| old_line_of.get(new + step) == Some(&Some(old + step)))
                .filter_map(|step| {
                    let end = pattern_spans[old + step]?.end;
                    let last = file_spans
                        .binary_search_by_key(&end, |span| span.end)
                        .ok()?;
                    Some((step + 1, file_spans[first].line..=file_spans[last].line))
                })
                .last()
        });
        match kept {
            Some((taken, file_lines)) => {
                anchors.extend(file_lines.clone().zip(result.len()..));
                result.extend(window[file_lines].iter().map(|line| (*line).to_owned()));
                new += taken;
            }
            None => {
                result.push(new_lines[new].clone());
                new += 1;
            }
        }
    }
    (result, anchors)
}

/// Like `apply_update_chunks`, but reports a miss with the chunk's zero-based
/// index in this update block and what was missing, so the change page can show
/// both. The returned error text is unchanged.
#[doc(hidden)]
pub fn apply_update_chunks_reporting(
    original_content: &str,
    file_path: &str,
    chunks: &[UpdateFileChunk],
    report_miss: impl FnMut(usize, PatchMiss<'_>),
) -> Result<PatchedText, String> {
    // Set a leading byte order mark aside: neither the agent nor the reply can
    // see it, so a mark kept on line 1 would keep patches from matching that
    // line. A patch may still spell it out. With another mark inside the file
    // the two could not be told apart, so there the text is matched as it is.
    let unmarked = original_content
        .strip_prefix(BYTE_ORDER_MARK)
        .filter(|text| !text.contains(BYTE_ORDER_MARK));
    let Some(unmarked) = unmarked else {
        return apply_chunks(original_content, file_path, chunks, report_miss);
    };
    // A patch that quotes the mark on an old line and leaves it out of the
    // new ones asks for its removal.
    let has_mark = |lines: &[String]| lines.iter().any(|line| line.starts_with(BYTE_ORDER_MARK));
    let removes_mark = chunks
        .iter()
        .any(|chunk| has_mark(&chunk.old_lines) && !has_mark(&chunk.new_lines));
    let strip = |line: &String| {
        line.strip_prefix(BYTE_ORDER_MARK)
            .unwrap_or(line)
            .to_owned()
    };
    let chunks: Vec<UpdateFileChunk> = chunks
        .iter()
        .map(|chunk| UpdateFileChunk {
            old_lines: chunk.old_lines.iter().map(strip).collect(),
            new_lines: chunk.new_lines.iter().map(strip).collect(),
            context: chunk.context.clone(),
            change_context: chunk.change_context.as_ref().map(strip),
            is_end_of_file: chunk.is_end_of_file,
        })
        .collect();
    let mut patched = apply_chunks(unmarked, file_path, &chunks, report_miss)?;
    if !removes_mark {
        patched.content.insert(0, BYTE_ORDER_MARK);
    }
    Ok(patched)
}

const BYTE_ORDER_MARK: char = '\u{feff}';

fn apply_chunks(
    original_content: &str,
    file_path: &str,
    chunks: &[UpdateFileChunk],
    mut report_miss: impl FnMut(usize, PatchMiss<'_>),
) -> Result<PatchedText, String> {
    let line_ending = LineEnding::dominant(original_content).as_str();
    // Remember at split time whether the file ended with a newline. The join below
    // must restore the terminator sentinel from this flag: once the lines are in a
    // buffer, a real trailing empty line (a file ending in two newlines) is
    // indistinguishable from the split terminator, so re-inferring it there loses
    // one terminal newline on every update to such files.
    let had_trailing_newline = original_content.ends_with('\n');
    // Remove CRLF's carriage return before matching, then restore the chosen convention on output.
    let mut original_lines: Vec<String> = original_content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();

    if original_lines.last().is_some_and(String::is_empty) {
        original_lines.pop();
    }

    let line_refs = line_refs(&original_lines);
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut contexts = std::collections::BTreeMap::new();
    // Start line, match pass and outcome of every loosely matched hunk.
    let mut loose_matches: Vec<(usize, u8, AddedLines)> = Vec::new();
    let mut line_index = 0;

    let ambiguous =
        |message| format!("{message} in {file_path}; add unique context or an EOF anchor");
    for (hunk_index, chunk) in chunks.iter().enumerate() {
        let change_context = chunk
            .change_context
            .as_ref()
            .filter(|context| !context.is_empty());
        if let Some(context) = change_context {
            let context_pattern = [context.as_str()];
            let Some(context_match) =
                seek_sequence_tiered_checked(&line_refs, &context_pattern, line_index, false)
                    .map_err(ambiguous)?
            else {
                report_miss(hunk_index, PatchMiss::Context(context));
                return Err(format!("Failed to find context '{context}' in {file_path}"));
            };
            line_index = context_match.found + context_match.line_count;
        }

        if chunk.old_lines.is_empty() {
            let insertion_idx = if change_context.is_some() {
                line_index
            } else {
                line_refs.len()
            };
            replacements.push((insertion_idx, 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pattern = chunk.old_lines.clone();
        let mut new_slice = chunk.new_lines.clone();
        let trailing_blank = pattern.last().is_some_and(String::is_empty);
        let keeps_trailing_blank = new_slice.last().is_some_and(String::is_empty);
        let mut matched =
            seek_sequence_tiered_strings(&line_refs, &pattern, line_index, chunk.is_end_of_file)
                .map_err(ambiguous)?;

        if trailing_blank && !keeps_trailing_blank && !chunk.is_end_of_file {
            // Reflow spans end at the last nonblank line. A blank deletion
            // must match and consume the lines immediately after that span.
            matched = matched.and_then(|mut span| {
                if span.tier == MatchTier::Reflow {
                    let blanks = pattern
                        .iter()
                        .rev()
                        .take_while(|line| line.is_empty())
                        .count();
                    let end = span.found + span.line_count;
                    if !line_refs
                        .get(end..end + blanks)?
                        .iter()
                        .all(|line| line.trim().is_empty())
                    {
                        return None;
                    }
                    span.line_count += blanks;
                }
                Some(span)
            });
        }

        if matched.is_none() && trailing_blank && (chunk.is_end_of_file || keeps_trailing_blank) {
            pattern.pop();
            if keeps_trailing_blank {
                new_slice.pop();
            }
            matched = seek_sequence_tiered_strings(
                &line_refs,
                &pattern,
                line_index,
                chunk.is_end_of_file,
            )
            .map_err(ambiguous)?;
        }

        if let Some(sequence_match) = matched {
            if sequence_match.tier != MatchTier::Exact {
                let (segment, added, context) = loose_replacement(
                    &line_refs,
                    file_path,
                    &pattern,
                    new_slice,
                    &chunk.context,
                    sequence_match,
                );
                new_slice = segment;
                loose_matches.push((sequence_match.found, tier_pass(sequence_match.tier), added));
                contexts.insert(sequence_match.found, context);
            } else {
                let context: Vec<_> = chunk
                    .context
                    .iter()
                    .copied()
                    .filter(|&(old, new)| {
                        old < sequence_match.line_count
                            && new < new_slice.len()
                            && line_refs[sequence_match.found + old] == new_slice[new]
                    })
                    .collect();
                contexts.insert(sequence_match.found, context);
            }
            replacements.push((sequence_match.found, sequence_match.line_count, new_slice));
            line_index = sequence_match.found + sequence_match.line_count;
        } else {
            let new_slice_trimmed: Vec<String> = new_slice
                .iter()
                .filter(|line| !line.trim().is_empty())
                .cloned()
                .collect();
            let already_applied = !new_slice_trimmed.is_empty()
                && seek_sequence_strings(&line_refs, &new_slice_trimmed, 0, chunk.is_end_of_file)
                    .is_some();

            let pattern_refs: Vec<&str> = pattern.iter().map(String::as_str).collect();
            let nearest = find_nearest_miss(&line_refs, &pattern_refs, original_content.len());
            let miss = PatchMiss::ExpectedLines {
                expected: &chunk.old_lines,
                nearest: match nearest {
                    NearestMissSearch::Found(candidate) => Some((
                        candidate.start + 1,
                        &line_refs[candidate.start
                            ..candidate
                                .end
                                .min(candidate.start + NEAREST_MISS_RENDER_LINES)],
                    )),
                    _ => None,
                },
            };
            report_miss(hunk_index, miss);
            let nearest_miss =
                render_nearest_miss(&line_refs, &pattern_refs, original_content.len(), nearest);
            let tried_tiers =
                "exact, trimEnd, trim, indent (tab/space), unicode, reflow (whitespace-normalized)";
            let already_applied_hint = if already_applied {
                "\n\nHint: the replacement content for this hunk already appears in the file. \
                 The patch may have been partially applied in a prior turn — re-read the file \
                 to confirm which hunks still need to apply."
            } else {
                ""
            };

            return Err(format!(
                "Failed to find expected lines in {file_path}:\n{}\n\n\
                 Tried match tiers: {tried_tiers}.\n\n{nearest_miss}{already_applied_hint}",
                chunk.old_lines.join("\n")
            ));
        }
    }

    replacements.sort_by(|left, right| left.0.cmp(&right.0));
    let loose_match_notices = loose_match_notices(&loose_matches, &replacements);

    let mut changes = LineChanges::default();
    let (mut old, mut new) = (0, 0);
    for (start, count, replacement) in &replacements {
        let kept = start.saturating_sub(old);
        changes.keep_run(old, new, kept);
        new += kept;
        if *count > 0 {
            if let Some(context) = contexts.get(start) {
                for &(left, right) in context {
                    changes.keep(start + left, new + right);
                }
            }
        }
        old = start + count;
        new += replacement.len();
    }
    let kept = original_lines.len() - old;
    changes.keep_run(old, new, kept);
    new += kept;
    let line_changes = changes.finish(original_lines.len(), new);

    let mut result = original_lines;
    for (start_idx, old_len, new_segment) in replacements.into_iter().rev() {
        result.splice(start_idx..start_idx + old_len, new_segment);
    }

    // Restore the original file's terminator sentinel without inferring one from
    // the patched lines. A replacement or append can change the last line's text,
    // but must not add a final newline to a file that did not have one. When the
    // original ended in two newlines, its real trailing empty line is already in
    // the buffer and remains distinct from this sentinel.
    if had_trailing_newline {
        result.push(String::new());
    }

    Ok(PatchedText {
        content: result.join(line_ending),
        line_changes,
        loose_match_notices,
    })
}

/// One notice per kind of loose match, with each hunk's 1-based line in the
/// patched text.
fn loose_match_notices(
    loose_matches: &[(usize, u8, AddedLines)],
    replacements: &[(usize, usize, Vec<String>)],
) -> Vec<String> {
    let mut lines_by_kind = std::collections::BTreeMap::<(u8, AddedLines), Vec<usize>>::new();
    for &(found, pass, added) in loose_matches {
        let mut line = found + 1;
        for (start, removed, inserted) in replacements {
            // A pure insertion at the hunk's own line goes in front of it.
            if *start < found || (*start == found && *removed == 0) {
                line = line + inserted.len() - removed;
            }
        }
        lines_by_kind.entry((pass, added)).or_default().push(line);
    }
    lines_by_kind
        .into_iter()
        .filter_map(|((pass, added), lines)| loose_match_notice(pass, added, &lines))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_chunks_builds_file_line_refs_once() {
        let first = context_chunk("start", &["old"], &["new"]);
        let mut last = context_chunk("end", &["before"], &["after"]);
        last.is_end_of_file = true;
        FILE_LINE_REF_BUILDS.with(|count| count.set(0));
        assert_eq!(
            apply_update_chunks("start\nold\nkeep\nend\nbefore\n", "f.txt", &[first, last])
                .unwrap(),
            "start\nnew\nkeep\nend\nafter\n"
        );
        assert_eq!(FILE_LINE_REF_BUILDS.with(std::cell::Cell::get), 1);
    }

    fn chunk(old_lines: &[&str], new_lines: &[&str]) -> UpdateFileChunk {
        UpdateFileChunk {
            old_lines: old_lines.iter().map(|line| (*line).to_owned()).collect(),
            new_lines: new_lines.iter().map(|line| (*line).to_owned()).collect(),
            change_context: None,
            is_end_of_file: false,
            ..Default::default()
        }
    }

    fn context_chunk(context: &str, old_lines: &[&str], new_lines: &[&str]) -> UpdateFileChunk {
        UpdateFileChunk {
            old_lines: old_lines.iter().map(|line| (*line).to_owned()).collect(),
            new_lines: new_lines.iter().map(|line| (*line).to_owned()).collect(),
            change_context: Some(context.to_owned()),
            is_end_of_file: false,
            ..Default::default()
        }
    }

    fn eof_chunk(old_lines: &[&str], new_lines: &[&str]) -> UpdateFileChunk {
        UpdateFileChunk {
            old_lines: old_lines.iter().map(|line| (*line).to_owned()).collect(),
            new_lines: new_lines.iter().map(|line| (*line).to_owned()).collect(),
            change_context: None,
            is_end_of_file: true,
            ..Default::default()
        }
    }

    fn assert_apply_error(original: &str, file_path: &str, chunks: &[UpdateFileChunk]) -> String {
        apply_update_chunks(original, file_path, chunks).unwrap_err()
    }

    #[test]
    fn missing_change_context_matches_patch_parser_test_60_72() {
        let chunks = [context_chunk("missing line", &["beta"], &["updated beta"])];
        assert_eq!(
            assert_apply_error("alpha\nbeta\n", "src/example.ts", &chunks),
            "Failed to find context 'missing line' in src/example.ts"
        );
    }

    #[test]
    fn missing_old_lines_error_format_matches_patch_parser_test_74_85() {
        let chunks = [chunk(&["missing line"], &["replacement line"])];
        assert_eq!(
            assert_apply_error("alpha\nbeta\n", "src/example.ts", &chunks),
            "Failed to find expected lines in src/example.ts:\nmissing line\n\n\
             Tried match tiers: exact, trimEnd, trim, indent (tab/space), unicode, reflow (whitespace-normalized).\n\n\
             Nearest miss: no similar region found."
        );
    }

    #[test]
    fn already_applied_hint_matches_patch_parser_test_87_103() {
        let chunks = [chunk(
            &["const mainQuota = await getFreshMainQuota(auth.access, storage)"],
            &["const mainQuota = await getMainQuotaForRouting(auth.access, storage)"],
        )];
        let file_with_rewrite_already_applied =
            "alpha\nconst mainQuota = await getMainQuotaForRouting(auth.access, storage)\nbeta\n";

        assert!(
            assert_apply_error(file_with_rewrite_already_applied, "src/example.ts", &chunks)
                .contains("already appears in the file")
        );
    }

    #[test]
    fn absent_old_and_new_lines_have_no_already_applied_hint_matches_patch_parser_test_105_122() {
        let chunks = [chunk(&["missing old line"], &["missing new line"])];
        let message = assert_apply_error("unrelated content\n", "src/example.ts", &chunks);
        assert!(message.contains("Failed to find expected lines"));
        assert!(!message.contains("already appears in the file"));
    }

    #[test]
    fn spaces_patch_matches_tab_file_matches_patch_parser_test_124_147() {
        let file = "function foo() {\n\treturn 42;\n}\n";
        let chunks = [chunk(&["    return 42;"], &["    return 43;"])];

        assert_eq!(
            apply_update_chunks(file, "src/foo.ts", &chunks).unwrap(),
            "function foo() {\n    return 43;\n}\n"
        );
    }

    #[test]
    fn tab_patch_matches_spaces_file_matches_patch_parser_test_149_162() {
        let file = "function foo() {\n    return 42;\n}\n";
        let chunks = [chunk(&["\treturn 42;"], &["\treturn 43;"])];

        assert_eq!(
            apply_update_chunks(file, "src/foo.ts", &chunks).unwrap(),
            "function foo() {\n\treturn 43;\n}\n"
        );
    }

    #[test]
    fn closest_match_diagnostic_matches_patch_parser_test_164_195() {
        let file =
            "function foo() {\n  const x = 1;\n  const y = 2;\n  const z = 3;\n  return x + y + z;\n}\n";
        let chunks = [chunk(
            &["  const x = 1;", "  const y = 2;", "  const Q = 99;"],
            &["  const x = 1;", "  const y = 2;", "  const Q = 100;"],
        )];

        let message = assert_apply_error(file, "src/foo.ts", &chunks);
        assert!(message.contains("Nearest miss at lines 2-4 (matched 2/3 context lines):"));
        assert!(message.contains("  2 |   const x = 1;"));
        assert!(message.contains("  3 |   const y = 2;"));
        assert!(message.contains("  4 |   const z = 3;"));
        assert!(message.contains(
            "First divergence: wanted line 3 `  const Q = 99;` vs file line 4 `  const z = 3;`"
        ));
    }

    #[test]
    fn tried_tiers_diagnostic_matches_patch_parser_test_197_221() {
        let chunks = [chunk(&["completely unrelated line"], &["replacement"])];
        let message = assert_apply_error("alpha\nbeta\ngamma\n", "src/foo.ts", &chunks);

        assert!(message.contains("Tried match tiers:"));
        assert!(message.contains("exact"));
        assert!(message.contains("trim"));
        assert!(message.contains("indent"));
        assert!(message.contains("unicode"));
    }

    #[test]
    fn oversized_file_failure_explains_that_nearest_miss_was_skipped() {
        let synthetic_file = "x".repeat(NEAREST_MISS_MAX_FILE_BYTES + 1);
        let chunks = [chunk(&["wanted content"], &["replacement"])];

        let message = assert_apply_error(&synthetic_file, "src/large.txt", &chunks);
        assert!(message.contains("Nearest miss skipped: file is"));
        assert!(message.contains("above the 2 MiB diagnostic limit"));
    }

    #[test]
    fn reflow_one_line_to_three_line_split_matches_patch_parser_test_225_240() {
        let original =
            "function demo() {\n  const value = alpha +\n    beta +\n    gamma;\n  return value;\n}\n";
        let chunks = [chunk(
            &["  const value = alpha + beta + gamma;"],
            &["  const value = alpha + beta + delta;"],
        )];

        assert_eq!(
            apply_update_chunks(original, "src/demo.ts", &chunks).unwrap(),
            "function demo() {\n  const value = alpha + beta + delta;\n  return value;\n}\n"
        );
    }

    #[test]
    fn reflow_three_line_to_one_line_join_matches_patch_parser_test_242_254() {
        let original = "function demo() {\n  const value = alpha + beta + gamma;\n}\n";
        let chunks = [chunk(
            &["  const value = alpha +", "    beta +", "    gamma;"],
            &["  const value = alpha +", "    beta +", "    delta;"],
        )];

        assert_eq!(
            apply_update_chunks(original, "src/demo.ts", &chunks).unwrap(),
            "function demo() {\n  const value = alpha +\n    beta +\n    delta;\n}\n"
        );
    }

    #[test]
    fn ambiguous_reflow_rejects_matches_patch_parser_test_256_269() {
        let original =
            "const value = alpha +\n  beta +\n  gamma;\n\nconst value = alpha +\n  beta +\n  gamma;\n";
        let chunks = [chunk(
            &["const value = alpha + beta + gamma;"],
            &["const value = alpha + beta + delta;"],
        )];

        assert!(assert_apply_error(original, "src/demo.ts", &chunks)
            .contains("Failed to find expected lines in src/demo.ts"));
    }

    #[test]
    fn reflow_near_miss_rejects_matches_patch_parser_test_271_282() {
        let chunks = [chunk(
            &["const value = alpha + beta + delta;"],
            &["const value = alpha + beta + epsilon;"],
        )];

        assert!(assert_apply_error(
            "const value = alpha +\n  beta +\n  gamma;\n",
            "src/demo.ts",
            &chunks,
        )
        .contains("Failed to find expected lines in src/demo.ts"));
    }

    #[test]
    fn contiguous_match_wins_before_reflow_matches_patch_parser_test_284_299() {
        let original =
            "const value = alpha +\n  beta +\n  gamma;\nconst value = alpha + beta + gamma;\n";
        let chunks = [chunk(
            &["const value = alpha + beta + gamma;"],
            &["const value = alpha + beta + delta;"],
        )];

        assert_eq!(
            apply_update_chunks(original, "src/demo.ts", &chunks).unwrap(),
            "const value = alpha +\n  beta +\n  gamma;\nconst value = alpha + beta + delta;\n"
        );
    }

    #[test]
    fn strict_tiers_stay_ahead_of_reflow_matches_patch_parser_test_301_342() {
        let cases = [
            (
                "src/rstrip.ts",
                "const value = alpha +\n  beta +\n  gamma;\nconst value = alpha + beta + gamma;   \n",
                vec!["const value = alpha + beta + gamma;"],
                "const value = alpha +\n  beta +\n  gamma;\nconst value = alpha + beta + delta;\n",
            ),
            (
                "src/trim.ts",
                "const value = alpha +\n  beta +\n  gamma;\n  const value = alpha + beta + gamma;\n",
                vec!["const value = alpha + beta + gamma;"],
                "const value = alpha +\n  beta +\n  gamma;\n  const value = alpha + beta + delta;\n",
            ),
            (
                "src/unicode.ts",
                "const label =\n  \"alpha\";\nconst label = “alpha”;\n",
                vec!["const label = \"alpha\";"],
                "const label =\n  \"alpha\";\nconst value = alpha + beta + delta;\n",
            ),
        ];

        for (file_path, original, old_lines, expected) in cases {
            let chunks = [chunk(&old_lines, &["const value = alpha + beta + delta;"])];
            assert_eq!(
                apply_update_chunks(original, file_path, &chunks).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn pure_insertion_with_context_matches_patch_parser_test_345_367() {
        let original = "function foo() {\n  return 1;\n}\n\nfunction bar() {\n  return 2;\n}\n";
        let chunks = [context_chunk("function foo() {", &[], &["  const x = 42;"])];

        let result = apply_update_chunks(original, "src/example.ts", &chunks).unwrap();
        assert_eq!(
            result,
            "function foo() {\n  const x = 42;\n  return 1;\n}\n\nfunction bar() {\n  return 2;\n}\n"
        );
        assert!(!result.contains("  return 2;\n  const x = 42;"));
    }

    #[test]
    fn pure_insertion_without_context_matches_patch_parser_test_369_380() {
        let original = "alpha\nbeta\n";
        let chunks = [chunk(&[], &["gamma"])];

        assert_eq!(
            apply_update_chunks(original, "src/example.ts", &chunks).unwrap(),
            "alpha\nbeta\ngamma\n"
        );
    }

    #[test]
    fn pure_insertion_does_not_short_circuit_matches_patch_parser_test_382_397() {
        let original = "import a;\nimport b;\n\nconst x = 1;\n";
        let chunks = [context_chunk("import a;", &[], &["import inserted;"])];

        assert_eq!(
            apply_update_chunks(original, "src/example.ts", &chunks).unwrap(),
            "import a;\nimport inserted;\nimport b;\n\nconst x = 1;\n"
        );
    }

    #[test]
    fn eof_hunk_applies_final_occurrence_matches_patch_parser_test_400_414() {
        let original = "header\nmarker\nold\nmiddle\nmarker\nold\n";
        let chunks = [eof_chunk(&["marker", "old"], &["marker", "new"])];

        assert_eq!(
            apply_update_chunks(original, "src/eof.ts", &chunks).unwrap(),
            "header\nmarker\nold\nmiddle\nmarker\nnew\n"
        );
    }

    #[test]
    fn eof_hunk_rejects_forward_scan_matches_patch_parser_test_416_429() {
        let original = "header\nmarker\nold\nmiddle\nmarker\nchanged\n";
        let chunks = [eof_chunk(&["marker", "old"], &["marker", "new"])];

        assert!(assert_apply_error(original, "src/eof.ts", &chunks)
            .contains("Failed to find expected lines in src/eof.ts"));
    }

    #[test]
    fn trailing_empty_line_hunk_keeps_real_blank_line() {
        let chunks = [chunk(&["alpha", ""], &["beta", ""])];

        // The full old pattern ["alpha", ""] never matches the one-line file at the
        // strict tiers; the reflow tier matches just "alpha", so new_lines' trailing
        // "" survives into the buffer. The join previously absorbed that empty line
        // as the terminator sentinel (yielding "beta\n"); since the terminator is
        // now tracked from the original content instead of inferred from the last
        // line, the empty line is real content and the output gains a blank line.
        assert_eq!(
            apply_update_chunks("alpha\n", "src/trailing.ts", &chunks).unwrap(),
            "beta\n\n"
        );
    }

    #[test]
    fn non_eof_hunk_rejects_unmatched_blank_deletion() {
        let chunks = [chunk(&["target", ""], &["updated"])];
        let error = apply_update_chunks("target\nkeep\n", "sample.txt", &chunks).unwrap_err();
        assert!(error.to_string().contains("Failed to find expected lines"));
    }

    #[test]
    fn reflowed_hunk_consumes_matching_trailing_blank_deletion() {
        let chunks = [chunk(&["target word", ""], &["updated"])];
        let patched = apply_update_chunks("target\nword\n\nkeep\n", "sample.txt", &chunks).unwrap();
        assert_eq!(patched, "updated\nkeep\n");
    }

    #[test]
    fn crlf_replacements_and_insertions_use_crlf_bytes() {
        let replacement = apply_update_chunks(
            "alpha\r\nold\r\nomega\r\n",
            "src/crlf.txt",
            &[chunk(&["old"], &["new"])],
        )
        .unwrap();
        assert_eq!(replacement.as_bytes(), b"alpha\r\nnew\r\nomega\r\n");

        let insertion = apply_update_chunks(
            "alpha\r\nomega\r\n",
            "src/crlf.txt",
            &[chunk(&[], &["inserted"])],
        )
        .unwrap();
        assert_eq!(insertion.as_bytes(), b"alpha\r\nomega\r\ninserted\r\n");
    }

    #[test]
    fn mixed_files_follow_dominant_newline_policy() {
        let mixed = apply_update_chunks(
            "alpha\r\nold\nomega\r\n",
            "src/mixed.txt",
            &[chunk(&["old"], &["new"])],
        )
        .unwrap();
        assert_eq!(mixed.as_bytes(), b"alpha\r\nnew\r\nomega\r\n");
    }

    #[test]
    fn unterminated_multiline_updates_and_appends_keep_missing_final_newline() {
        let replacement = apply_update_chunks(
            "alpha\nold",
            "src/multiline.txt",
            &[chunk(&["old"], &["new", "omega"])],
        )
        .unwrap();
        assert_eq!(replacement.as_bytes(), b"alpha\nnew\nomega");

        let append = apply_update_chunks(
            "alpha\nomega",
            "src/append.txt",
            &[chunk(&[], &["inserted"])],
        )
        .unwrap();
        assert_eq!(append.as_bytes(), b"alpha\nomega\ninserted");
    }

    #[test]
    fn unterminated_crlf_update_keeps_crlf_without_final_newline() {
        let result =
            apply_update_chunks("alpha\r\nold", "src/crlf.txt", &[chunk(&["old"], &["new"])])
                .unwrap();
        assert_eq!(result.as_bytes(), b"alpha\r\nnew");
    }

    #[test]
    fn lf_updates_keep_existing_byte_behavior() {
        let cases = [
            (
                "alpha\nold\nomega\n",
                chunk(&["old"], &["new"]),
                b"alpha\nnew\nomega\n".as_slice(),
            ),
            (
                "alpha\nomega\n",
                chunk(&[], &["inserted"]),
                b"alpha\nomega\ninserted\n".as_slice(),
            ),
            (
                "alpha\nold",
                chunk(&["old"], &["new"]),
                b"alpha\nnew".as_slice(),
            ),
        ];

        for (original, update, expected) in cases {
            let result = apply_update_chunks(original, "src/lf.txt", &[update]).unwrap();
            assert_eq!(result.as_bytes(), expected);
        }
    }

    #[test]
    fn update_preserves_two_terminal_newlines() {
        // Regression repro: "alpha\n\n" splits to ["alpha", "", ""]; popping the split
        // terminator leaves a REAL trailing empty line, which the join previously
        // mistook for the sentinel and emitted "beta\n" (one newline lost).
        let result = apply_update_chunks(
            "alpha\n\n",
            "src/double.txt",
            &[chunk(&["alpha"], &["beta"])],
        )
        .unwrap();
        assert_eq!(result.as_bytes(), b"beta\n\n");
    }

    #[test]
    fn update_keeps_single_terminal_newline() {
        let result =
            apply_update_chunks("alpha\n", "src/single.txt", &[chunk(&["alpha"], &["beta"])])
                .unwrap();
        assert_eq!(result.as_bytes(), b"beta\n");
    }

    #[test]
    fn update_preserves_unterminated_single_line_json() {
        let result = apply_update_chunks(
            r#"{"value":"old"}"#,
            "src/single.json",
            &[chunk(&[r#"{"value":"old"}"#], &[r#"{"value":"new"}"#])],
        )
        .unwrap();
        assert_eq!(result.as_bytes(), br#"{"value":"new"}"#);
    }

    #[test]
    fn hunk_that_explicitly_deletes_blank_line_still_deletes_it() {
        let interior = apply_update_chunks(
            "alpha\n\nbeta\n",
            "src/delete-blank.txt",
            &[chunk(&["alpha", ""], &["beta"])],
        )
        .unwrap();
        assert_eq!(interior.as_bytes(), b"beta\nbeta\n");

        // Deleting the trailing blank line of a two-newline file leaves exactly one
        // terminal newline: the hunk consumed the real empty line, the sentinel is
        // still restored.
        let trailing = apply_update_chunks(
            "alpha\n\n",
            "src/delete-trailing.txt",
            &[chunk(&["alpha", ""], &["beta"])],
        )
        .unwrap();
        assert_eq!(trailing.as_bytes(), b"beta\n");
    }

    #[test]
    fn crlf_with_two_terminal_newlines_preserves_majority_convention() {
        // The dominant line ending must compose with the
        // tracked terminator: both terminal newlines survive, both as CRLF.
        let result = apply_update_chunks(
            "alpha\r\n\r\n",
            "src/crlf-double.txt",
            &[chunk(&["alpha"], &["beta"])],
        )
        .unwrap();
        assert_eq!(result.as_bytes(), b"beta\r\n\r\n");
    }
}

#[cfg(test)]
mod audit11_regressions {
    use super::*;

    #[test]
    fn context_free_append_keeps_real_final_blank_before_inserted_lines() {
        let chunk = UpdateFileChunk {
            old_lines: Vec::new(),
            new_lines: vec!["new".into()],
            change_context: None,
            is_end_of_file: false,
            ..Default::default()
        };
        for (source, expected) in [
            ("\u{feff}old\r\n\r\n", "\u{feff}old\r\n\r\nnew\r\n"),
            ("old\n\n", "old\n\nnew\n"),
        ] {
            let content =
                apply_update_chunks(source, "file.txt", std::slice::from_ref(&chunk)).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file.txt");
            let config = crate::config::Config {
                format_on_edit: false,
                ..Default::default()
            };
            crate::edit::write_format_validate(
                &crate::edit::test_launcher::Unconfined,
                &path,
                &content,
                &config,
                &serde_json::json!({}),
            )
            .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), expected.as_bytes());
        }
    }
}

#[cfg(test)]
mod approved_audit11 {
    use super::*;

    #[test]
    fn ambiguous_later_hunk_does_not_commit_an_earlier_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let original = "\u{feff}head\r\n  target\r\nother\r\n\ttarget\r\n";
        std::fs::write(&path, original.as_bytes()).unwrap();
        let chunks = [
            UpdateFileChunk {
                old_lines: vec!["\u{feff}head".into()],
                new_lines: vec!["\u{feff}changed".into()],
                change_context: None,
                is_end_of_file: false,
                ..Default::default()
            },
            UpdateFileChunk {
                old_lines: vec!["target".into()],
                new_lines: vec!["replacement".into()],
                change_context: None,
                is_end_of_file: false,
                ..Default::default()
            },
        ];
        let result = apply_update_chunks(original, "a.txt", &chunks);
        if let Ok(changed) = &result {
            std::fs::write(&path, changed.as_bytes()).unwrap();
        }
        assert!(
            result.is_err(),
            "ambiguous fallback must refuse before commit"
        );
        assert_eq!(std::fs::read(path).unwrap(), original.as_bytes());
    }
}

#[cfg(test)]
mod loose_match_tests {
    use super::*;
    use crate::patch::parser::parse_update_file_chunks;

    /// Apply the hunk lines in `patch` (with their ` `, `-` and `+` marks).
    fn apply(original: &str, path: &str, patch: &str) -> PatchedText {
        let lines: Vec<&str> = patch.split('\n').collect();
        let (chunks, _) = parse_update_file_chunks(&lines, 0);
        apply_update_chunks_reporting(original, path, &chunks, |_, _| {}).unwrap()
    }

    #[test]
    fn exact_hunks_have_no_notice() {
        let patched = apply("a\n\n b\n", "f.txt", "@@\n a\n \n- b\n+ c");
        assert_eq!(patched.content, "a\n\n c\n");
        assert!(patched.loose_match_notices.is_empty());
    }

    #[test]
    fn trailing_whitespace_on_context_lines_stays() {
        let patched = apply("keep  \nold\n", "f.txt", "@@\n keep\n-old\n+new");
        assert_eq!(patched.content, "keep  \nnew\n");
        assert_eq!(
            patched.loose_match_notices,
            ["The hunk at line 1 matched only after ignoring trailing whitespace."]
        );
    }

    #[test]
    fn a_hunk_written_too_shallow_or_too_deep_lands_at_the_files_indentation() {
        let source = "def f(x):\n    if x:\n\n        a = 1\n        b = 2\n    return x\n";
        let expected = source.replace("b = 2\n", "b = 3\n        if b:\n            c = 4\n");
        for lead in ["", "    ", "            "] {
            // Starts with a blank context line, which has no indentation to compare.
            let patch = format!(
                "@@\n \n {lead}a = 1\n-{lead}b = 2\n+{lead}b = 3\n+{lead}if b:\n+{lead}    c = 4"
            );
            let patched = apply(source, "f.py", &patch);
            assert_eq!(patched.content, expected, "lead {lead:?}");
            assert_eq!(patched.loose_match_notices, ["The hunk at line 3 matched only after ignoring indentation and trailing whitespace; its added lines were re-indented to match the file."]);
        }
    }

    #[test]
    fn tabs_against_spaces_keep_the_patch_text_and_say_so() {
        let patched = apply(
            "function foo() {\n\tlet a;\n\treturn 42;\n}\n",
            "foo.ts",
            "@@\n     let a;\n-    return 42;\n+    return 43;",
        );
        assert_eq!(
            patched.content,
            "function foo() {\n\tlet a;\n    return 43;\n}\n"
        );
        assert_eq!(patched.loose_match_notices, ["The hunk at line 2 matched only after ignoring indentation and trailing whitespace; its added lines keep the patch's indentation, so check them."]);
    }

    #[test]
    fn uneven_indentation_keeps_the_patch_text_and_says_so() {
        let patched = apply(
            "if a:\n    b()\n    c()\n",
            "f.py",
            "@@\n if a:\n   b()\n-  c()\n+  d()",
        );
        assert_eq!(patched.content, "if a:\n    b()\n  d()\n");
        assert!(patched.loose_match_notices[0].contains("keep the patch's indentation"));
    }

    #[test]
    fn a_new_multi_line_string_keeps_its_text() {
        let patched = apply(
            "def f():\n    a = 1\n    b = 2\n",
            "f.py",
            "@@\n-a = 1\n+a = \"\"\"\n+text\n+\"\"\"\n b = 2",
        );
        assert_eq!(
            patched.content,
            "def f():\n    a = \"\"\"\ntext\n\"\"\"\n    b = 2\n"
        );
    }

    #[test]
    fn a_reflowed_hunk_keeps_context_wrapping_and_shifts_added_lines() {
        let source = "def f():\n    if x:\n        a = call(1,\n                 2)\n\n        log(a)\n        old()\n";
        let patched = apply(
            source,
            "f.py",
            "@@\n     a = call(1, 2)\n     log(a)\n-    old()\n+    new()",
        );
        assert_eq!(patched.content, source.replace("old()", "new()"));
        assert_eq!(patched.loose_match_notices, ["The hunk at line 3 matched only after ignoring line breaks and spacing; its added lines were re-indented to match the file."]);
    }

    #[test]
    fn a_context_line_sharing_a_file_line_with_a_change_keeps_the_patch_text() {
        let patched = apply("  f(a, b, c)\n", "f.ts", "@@\n   f(a,\n-  b,\n+  d,\n   c)");
        assert_eq!(patched.content, "  f(a,\n  d,\n  c)\n");
    }

    #[test]
    fn notices_group_hunks_and_count_lines_in_the_patched_file() {
        let patched = apply(
            "  a\nx\n  b\nx\n  c \n",
            "f.txt",
            "@@\n-a\n+a1\n+a2\n@@\n-b\n+b1\n@@\n-  c\n+  c1",
        );
        assert_eq!(patched.content, "  a1\n  a2\nx\n  b1\nx\n  c1\n");
        assert_eq!(
            patched.loose_match_notices,
            [
                "The hunk at line 6 matched only after ignoring trailing whitespace.",
                "The hunks at lines 1, 4 matched only after ignoring indentation and trailing whitespace; their added lines were re-indented to match the file.",
            ]
        );
    }
}

#[cfg(test)]
mod byte_order_mark_tests {
    use super::*;
    use crate::patch::parser::parse_update_file_chunks;

    fn apply(original: &str, patch: &str) -> Result<String, String> {
        let lines: Vec<&str> = patch.split('\n').collect();
        let (chunks, _) = parse_update_file_chunks(&lines, 0);
        apply_update_chunks(original, "f.txt", &chunks)
    }

    #[test]
    fn the_mark_may_be_left_out_or_spelled_out() {
        let source = "\u{feff}head\r\ntail\r\n";
        for (patch, expected) in [
            ("@@\n-head\n+new", "\u{feff}new\r\ntail\r\n"),
            ("@@\n-\u{feff}head\n+\u{feff}new", "\u{feff}new\r\ntail\r\n"),
            // A mark only on the new line must not leave the file with two.
            ("@@\n-head\n+\u{feff}new", "\u{feff}new\r\ntail\r\n"),
            ("@@\n head\n-tail\n+end", "\u{feff}head\r\nend\r\n"),
            ("@@ \u{feff}head\n-tail\n+end", "\u{feff}head\r\nend\r\n"),
            ("@@\n-head", "\u{feff}tail\r\n"),
            ("@@\n-\u{feff}head\n+head", "head\r\ntail\r\n"),
        ] {
            assert_eq!(apply(source, patch).as_deref(), Ok(expected), "{patch:?}");
        }
    }

    #[test]
    fn a_patch_can_add_a_mark_and_edit_a_line_with_one_inside_the_file() {
        assert_eq!(
            apply("head\n", "@@\n-head\n+\u{feff}head").unwrap(),
            "\u{feff}head\n"
        );
        assert_eq!(
            apply("\u{feff}a\n\u{feff}b\n", "@@\n-\u{feff}b\n+\u{feff}c").unwrap(),
            "\u{feff}a\n\u{feff}c\n"
        );
    }
}
