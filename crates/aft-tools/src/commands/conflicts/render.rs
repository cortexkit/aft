use crate::hashline::snapshot::{truncate_display_line, MAX_RENDER_LINE_LENGTH};
use crate::list_envelope::ListEnvelope;
use crate::list_surfaces::conflicts::build_conflict_lines_envelope;

use super::ConflictRegion;

const MAX_DISPLAY_CONFLICT_BYTES: usize = crate::tool_output::LIST_BODY_BYTES;

pub(super) struct FileSection {
    heading: String,
    regions: Vec<RegionSection>,
    shown: bool,
}

struct RegionSection {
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
            let mut after_marker = false;
            let lines = (start..=end)
                .map(|number| {
                    let source = lines[number - 1];
                    let marker = number == region.start_line
                        || number == region.end_line
                        || ((region.start_line..region.end_line).contains(&number)
                            && (source.starts_with("|||||||")
                                || (source.starts_with("=======")
                                    && source.bytes().all(|byte| byte == b'='))));
                    let preview = marker || (after_marker && number < region.end_line);
                    after_marker = marker;
                    let (display, _) = truncate_display_line(source, MAX_RENDER_LINE_LENGTH);
                    Line {
                        text: format!("{number:>4}: {display}\n"),
                        preview,
                        shown: false,
                    }
                })
                .collect();
            file.regions.push(RegionSection {
                lines,
                shown: false,
            });
            next_line = end + 1;
        }
        file
    }

    fn heading_bytes(&self) -> usize {
        self.heading.len() + 2 // heading newline and trailing blank line
    }

    fn full_bytes(&self) -> usize {
        self.heading_bytes()
            + self.regions.len().saturating_sub(1)
            + self
                .regions
                .iter()
                .flat_map(|region| &region.lines)
                .map(|line| line.text.len())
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
            total += region.lines.len();
            if !(full || region.shown) {
                continue;
            }
            if !first {
                output.push('\n');
            }
            first = false;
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
    fn preview_bytes(&self) -> usize {
        self.lines
            .iter()
            .filter(|line| line.preview)
            .map(|line| line.text.len())
            .sum()
    }
}

fn clip_heading(text: &str) -> String {
    // Git paths can contain newlines, so apply the cap to each display row.
    text.split('\n')
        .map(|line| truncate_display_line(line, MAX_RENDER_LINE_LENGTH).0)
        .collect::<Vec<_>>()
        .join("\n")
}

fn reserve(bytes_left: &mut usize, bytes: usize) -> bool {
    let Some(remainder) = bytes_left.checked_sub(bytes) else {
        return false;
    };
    *bytes_left = remainder;
    true
}

fn select_conflict_lines(files: &mut [FileSection], mut bytes_left: usize) {
    // Name every file we can before spending any bytes on its source lines.
    for file in &mut *files {
        file.shown = reserve(&mut bytes_left, file.heading_bytes());
    }
    // Short previews use only what they need and return the rest of their share.
    let mut previews: Vec<_> = files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.shown && !file.regions.is_empty())
        .map(|(index, file)| {
            let bytes: usize = file.regions.iter().map(RegionSection::preview_bytes).sum();
            (bytes, index)
        })
        .collect();
    previews.sort_unstable();
    let count = previews.len();
    for (served, (_, index)) in previews.into_iter().enumerate() {
        let share = bytes_left / (count - served);
        let mut spare = share;
        let mut previous_region_shown = false;
        for region in &mut files[index].regions {
            for line in region.lines.iter_mut().filter(|line| line.preview) {
                let separator = usize::from(previous_region_shown && !region.shown);
                line.shown = reserve(&mut spare, line.text.len() + separator);
                region.shown |= line.shown;
            }
            previous_region_shown |= region.shown;
        }
        bytes_left -= share - spare;
    }

    // Split spare bytes among files, letting short files return their unused share.
    let mut demand: Vec<_> = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let bytes: usize = file
                .regions
                .iter()
                .filter(|region| region.shown)
                .flat_map(|region| &region.lines)
                .filter(|line| !line.shown && !line.preview)
                .map(|line| line.text.len())
                .sum();
            (bytes > 0).then_some((bytes, index))
        })
        .collect();
    demand.sort_unstable();
    let count = demand.len();
    for (served, (_, index)) in demand.into_iter().enumerate() {
        let share = bytes_left / (count - served);
        let mut spare = share;
        for region in files[index]
            .regions
            .iter_mut()
            .filter(|region| region.shown)
        {
            for line in region
                .lines
                .iter_mut()
                .filter(|line| !line.shown && !line.preview)
            {
                line.shown = reserve(&mut spare, line.text.len());
            }
        }
        bytes_left -= share - spare;
    }
}

pub(super) fn render_conflicts(
    header: &str,
    mut files: Vec<FileSection>,
    possible_header: Option<(usize, &str)>,
) -> (String, Option<ListEnvelope>) {
    let mut output = clip_heading(header);
    let remaining = MAX_DISPLAY_CONFLICT_BYTES
        .saturating_sub(output.len() + possible_header.map_or(0, |(_, text)| text.len()));
    let full = files.iter().map(FileSection::full_bytes).sum::<usize>() <= remaining;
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
        let budget = first.heading_bytes() + first.regions[0].preview_bytes();
        select_conflict_lines(&mut files, budget);
        let mut output = String::new();
        for (i, file) in files.iter().enumerate() {
            let start = output.len();
            let (shown, _) = file.write(&mut output, false);
            assert!(output[start..].contains(&format!("── file-{i}.txt [1 conflict] ──\n")));
            assert!(shown > 0, "missing preview for file-{i}.txt");
        }
        assert!(output.len() <= budget);
    }
}
