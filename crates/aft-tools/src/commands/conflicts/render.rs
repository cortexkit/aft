use std::ops::{Range, RangeInclusive};

use crate::hashline::snapshot::{truncate_display_line, MAX_RENDER_LINE_LENGTH};
use crate::list_envelope::ListEnvelope;
use crate::list_surfaces::conflicts::build_conflict_lines_envelope;
use crate::tool_output::{line_count, LIST_BODY_LINES};

use super::ConflictRegion;

const MAX_DISPLAY_CONFLICT_BYTES: usize = crate::tool_output::LIST_BODY_BYTES;
const MAX_DISPLAY_CONFLICT_LINES: usize = LIST_BODY_LINES;
const MAX_INLINE_SIDE_LINES: usize = 40;
const SIDE_EDGE_LINES: usize = 3;
const REGION_HEADER_PREFIX: &str = "── Lines";
const OMITTED_LINES: &str =
    "   … <count> lines of <side> left out; read lines <range> of this file to see them.\n";

pub(super) struct FileSection {
    heading: String,
    regions: Vec<RegionSection>,
    shown: bool,
}

struct RegionSection {
    heading: String,
    lines: Vec<Line>,
    shown: bool,
}

struct Line {
    text: String,
    preview: bool,
    shown: bool,
}

impl FileSection {
    pub(super) fn diagnostic(heading: String) -> Self {
        Self {
            heading: clip_heading(&heading),
            regions: Vec::new(),
            shown: false,
        }
    }

    pub(super) fn from_regions(
        path: &str,
        content: &str,
        regions: &[ConflictRegion],
        context_lines: usize,
        unmerged: bool,
    ) -> Self {
        let word = if unmerged {
            "conflict"
        } else {
            "marker region"
        };
        let suffix = if regions.len() == 1 { "" } else { "s" };
        let mut file = Self::diagnostic(format!("── {path} [{} {word}{suffix}] ──", regions.len()));
        let lines: Vec<_> = content.lines().collect();
        let mut next_line = 1;
        for (i, region) in regions.iter().enumerate() {
            let start = next_line.max(region.start_line.saturating_sub(context_lines));
            let end = region.end_line.saturating_add(context_lines).min(
                regions
                    .get(i + 1)
                    .map_or(lines.len(), |next| next.start_line - 1),
            );
            file.regions
                .push(RegionSection::new(region, &lines, start..=end));
            next_line = end + 1;
        }
        file
    }

    fn heading_bytes(&self) -> usize {
        self.heading.len() + 2 // heading newline and trailing blank line
    }

    fn heading_lines(&self) -> usize {
        self.heading.split('\n').count() + 1 // heading rows and trailing blank line
    }

    fn full_bytes(&self) -> usize {
        self.heading_bytes()
            + self.regions.len().saturating_sub(1)
            + self
                .regions
                .iter()
                .map(|region| {
                    region.heading.len()
                        + region
                            .lines
                            .iter()
                            .map(|line| line.text.len())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    fn full_lines(&self) -> usize {
        self.heading_lines()
            + self.regions.len().saturating_sub(1)
            + self
                .regions
                .iter()
                .map(|region| 1 + region.lines.len())
                .sum::<usize>()
    }

    fn write(&self, output: &mut String, full: bool) -> (usize, usize) {
        let visible = full || self.shown;
        if visible {
            output.push_str(&self.heading);
            output.push('\n');
        }
        let mut shown = 0;
        let mut total = 0;
        let mut first = true;
        for region in &self.regions {
            // The budget counts the compact preview rows, not the source lines they replace.
            total += region.lines.len();
            if !(full || region.shown) {
                continue;
            }
            if !first {
                output.push('\n');
            }
            first = false;
            output.push_str(&region.heading);
            for line in &region.lines {
                if full || line.shown {
                    output.push_str(&line.text);
                    shown += 1;
                }
            }
        }
        if visible {
            output.push('\n');
        }
        if self.regions.is_empty() {
            // A diagnostic has one display row instead of numbered source lines.
            (usize::from(visible), 1)
        } else {
            (shown, total)
        }
    }
}

impl RegionSection {
    fn new(region: &ConflictRegion, source: &[&str], range: RangeInclusive<usize>) -> Self {
        let span = region.span();
        let base = span.base_lines.map_or_else(String::new, |count| {
            format!(", base: {count} {}", line_word(count))
        });
        let heading = format!(
            "{REGION_HEADER_PREFIX} {}-{} (ours: {} {}, theirs: {} {}{base}) ──\n",
            span.start_line,
            span.end_line,
            span.ours_lines,
            line_word(span.ours_lines),
            span.theirs_lines,
            line_word(span.theirs_lines),
        );
        let omissions = [
            ("ours", omitted_range(region.ours())),
            ("base", region.base().and_then(omitted_range)),
            ("theirs", omitted_range(region.theirs())),
        ];
        let markers = [
            Some(region.start_line),
            region.base_marker,
            region.separator,
            Some(region.end_line),
        ];
        let mut lines = Vec::new();
        let mut number = *range.start();
        while number <= *range.end() {
            if let Some((side, omitted)) = omissions.iter().find_map(|(side, range)| {
                range
                    .as_ref()
                    .filter(|range| range.start == number)
                    .map(|range| (side, range))
            }) {
                lines.push(Line {
                    text: OMITTED_LINES
                        .replace("<count>", &omitted.len().to_string())
                        .replace("<side>", side)
                        .replace("<range>", &format!("{number}-{}", omitted.end - 1)),
                    preview: true,
                    shown: false,
                });
                number = omitted.end;
                continue;
            }
            let preview = markers.into_iter().flatten().any(|marker| {
                number == marker || (number == marker + 1 && number < region.end_line)
            });
            let (display, _) = truncate_display_line(source[number - 1], MAX_RENDER_LINE_LENGTH);
            lines.push(Line {
                text: format!("{number:>4}: {display}\n"),
                preview,
                shown: false,
            });
            number += 1;
        }
        Self {
            heading,
            lines,
            shown: false,
        }
    }

    fn row_bytes(&self, preview: bool) -> usize {
        self.lines
            .iter()
            .filter(|line| line.preview == preview)
            .map(|line| line.text.len())
            .sum()
    }
}

fn line_word(count: usize) -> &'static str {
    if count == 1 {
        "line"
    } else {
        "lines"
    }
}

fn omitted_range(side: Range<usize>) -> Option<Range<usize>> {
    (side.len() > MAX_INLINE_SIDE_LINES)
        .then(|| side.start + SIDE_EDGE_LINES..side.end - SIDE_EDGE_LINES)
}

fn clip_heading(text: &str) -> String {
    // Git paths can contain newlines, so apply the cap to each display row.
    text.split('\n')
        .map(|line| truncate_display_line(line, MAX_RENDER_LINE_LENGTH).0)
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Copy)]
struct DisplayBudget {
    bytes: usize,
    lines: usize,
}

impl DisplayBudget {
    fn reserve(&mut self, bytes: usize, lines: usize) -> bool {
        if bytes > self.bytes || lines > self.lines {
            return false;
        }
        self.bytes -= bytes;
        self.lines -= lines;
        true
    }
}

fn select_conflict_lines(files: &mut [FileSection], mut remaining: DisplayBudget) {
    // Name every file we can before spending the budget on its source lines.
    for file in &mut *files {
        file.shown = remaining.reserve(file.heading_bytes(), file.heading_lines());
    }
    // Reserve room for block spans before spending any of the budget on previews.
    for file in files.iter_mut().filter(|file| file.shown) {
        let mut separator = 0;
        for region in &mut file.regions {
            region.shown = remaining.reserve(separator + region.heading.len(), separator + 1);
            if region.shown {
                separator = 1;
            }
        }
    }
    select_rows(files, &mut remaining, true);
    select_rows(files, &mut remaining, false);
}

fn select_rows(files: &mut [FileSection], remaining: &mut DisplayBudget, preview: bool) {
    // Split space among files, letting short files return their unused share.
    let mut demand: Vec<_> = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let bytes: usize = file
                .regions
                .iter()
                .filter(|region| region.shown)
                .map(|region| region.row_bytes(preview))
                .sum();
            (bytes > 0).then_some((bytes, index))
        })
        .collect();
    demand.sort_unstable();
    let count = demand.len();
    for (served, (_, index)) in demand.into_iter().enumerate() {
        let files_left = count - served;
        let share = DisplayBudget {
            bytes: remaining.bytes / files_left,
            lines: remaining.lines / files_left,
        };
        let mut spare = share;
        for region in files[index]
            .regions
            .iter_mut()
            .filter(|region| region.shown)
        {
            for line in region
                .lines
                .iter_mut()
                .filter(|line| line.preview == preview)
            {
                line.shown = spare.reserve(line.text.len(), 1);
            }
        }
        remaining.bytes -= share.bytes - spare.bytes;
        remaining.lines -= share.lines - spare.lines;
    }
}

pub(super) fn render_conflicts(
    header: &str,
    mut files: Vec<FileSection>,
    possible_header: Option<(usize, &str)>,
) -> (String, Option<ListEnvelope>) {
    let mut output = clip_heading(header);
    let possible_text = possible_header.map_or("", |(_, text)| text);
    let remaining = DisplayBudget {
        bytes: MAX_DISPLAY_CONFLICT_BYTES.saturating_sub(output.len() + possible_text.len()),
        lines: MAX_DISPLAY_CONFLICT_LINES
            .saturating_sub(line_count(&output) + line_count(possible_text)),
    };
    let full = files.iter().map(FileSection::full_bytes).sum::<usize>() <= remaining.bytes
        && files.iter().map(FileSection::full_lines).sum::<usize>() <= remaining.lines;
    if !full {
        select_conflict_lines(&mut files, remaining);
    }
    let (mut shown, mut total) = (0, 0);
    let body_start = output.len();
    for (i, file) in files.iter().enumerate() {
        if let Some((_, text)) = possible_header.filter(|(start, _)| i == *start) {
            output.push_str(text);
        }
        let (file_shown, file_total) = file.write(&mut output, full);
        shown += file_shown;
        total += file_total;
    }
    if output.len() != body_start {
        let end = output.trim_end().len();
        output.truncate(end);
    }
    let envelope = build_conflict_lines_envelope(shown, total);
    if let Some(trailer) = envelope
        .as_ref()
        .and_then(crate::list_surfaces::render_envelope_trailer)
    {
        output.push_str("\n\n");
        output.push_str(&trailer);
    }
    (output, envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff3_compacts_the_base_between_its_markers() {
        let content = format!(
            "<<<<<<< HEAD\nours\n||||||| base\n{}=======\n>>>>>>> branch\n",
            "ancestor\n".repeat(41)
        );
        let regions = super::super::find_conflict_regions(&content);
        let file = FileSection::from_regions("diff3.txt", &content, &regions, 0, true);
        let (output, envelope) = render_conflicts("", vec![file], None);
        assert!(output.contains("── Lines 1-46 (ours: 1 line, theirs: 0 lines, base: 41 lines) ──"));
        assert!(output.contains("  44: ancestor\n  45: =======\n  46: >>>>>>> branch"));
        assert!(output
            .contains("… 35 lines of base left out; read lines 7-41 of this file to see them."));
        assert!(envelope.is_none());
    }

    #[test]
    fn many_short_conflicts_stay_within_the_list_line_budget() {
        use crate::tool_output::{exceeds_limits, LIST_BODY_BYTES};

        // The smaller fixture has room for some non-preview rows; the larger one does not.
        for count in [220, 260] {
            let content = "<<<<<<< a\n\n\n\n=======\n\n\n\n>>>>>>> b\n".repeat(count);
            let regions = super::super::find_conflict_regions(&content);
            assert_eq!(regions.len(), count);
            let file = FileSection::from_regions("many.txt", &content, &regions, 0, true);
            let header = "1 file\nChecked repo root: repo\n\n";
            assert!(header.len() + file.full_bytes() < LIST_BODY_BYTES);

            let (output, envelope) = render_conflicts(header, vec![file], None);
            assert!(
                !exceeds_limits(&output),
                "{count} conflicts rendered {} lines, exceeding the tool result limit",
                line_count(&output)
            );
            let (body, trailer) = output.rsplit_once("\n\n").expect("budget trailer");
            assert!(line_count(body) <= LIST_BODY_LINES);
            assert_eq!(
                body.lines()
                    .filter(|line| line.starts_with("── Lines "))
                    .count(),
                count
            );
            let shown = body
                .lines()
                .filter(|line| {
                    line.split_once(':')
                        .is_some_and(|(number, _)| number.trim().parse::<usize>().is_ok())
                })
                .count();
            assert!(shown > 0 && shown < 9 * count);
            assert_eq!(
                trailer,
                format!(
                    "shown {shown} of {} lines (budget) · narrow: path",
                    9 * count
                )
            );
            assert_eq!(envelope.unwrap().shown, shown);
        }
    }

    #[test]
    fn tight_budget_keeps_every_heading_and_shares_preview_space() {
        let long = "x".repeat(MAX_RENDER_LINE_LENGTH);
        let conflict = format!(
            "<<<<<<< HEAD\n{long}\n||||||| base\n{long}\n=======\n{long}\n>>>>>>> branch\n"
        );
        let regions = super::super::find_conflict_regions(&conflict);
        let mut files: Vec<_> = (0..4)
            .map(|i| {
                FileSection::from_regions(&format!("file-{i}.txt"), &conflict, &regions, 0, true)
            })
            .collect();
        // There is enough for one full preview, but not enough for it and the other headings.
        let first = &files[0];
        let budget = files
            .iter()
            .map(|file| file.heading_bytes() + file.regions[0].heading.len())
            .sum::<usize>()
            + first.regions[0].row_bytes(true);
        select_conflict_lines(
            &mut files,
            DisplayBudget {
                bytes: budget,
                lines: LIST_BODY_LINES,
            },
        );
        let mut output = String::new();
        for (i, file) in files.iter().enumerate() {
            let start = output.len();
            let (shown, _) = file.write(&mut output, false);
            assert!(output[start..].contains(&format!("── file-{i}.txt [1 conflict] ──\n")));
            assert!(output[start..]
                .contains("── Lines 1-7 (ours: 1 line, theirs: 1 line, base: 1 line) ──"));
            assert!(shown > 0, "missing preview for file-{i}.txt");
        }
        assert!(output.len() <= budget);
    }
}
