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
    ) -> Self {
        let word = if regions.len() == 1 {
            "conflict"
        } else {
            "conflicts"
        };
        let mut file = Self::diagnostic(format!("── {path} [{} {word}] ──", regions.len()));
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

    fn show_preview(&mut self) {
        self.shown = true;
        for line in &mut self.lines {
            line.shown = line.preview;
        }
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
    // Give every file a chance to show its first region before adding later regions.
    for file in &mut *files {
        let bytes =
            file.heading_bytes() + file.regions.first().map_or(0, RegionSection::preview_bytes);
        if reserve(&mut bytes_left, bytes) {
            file.shown = true;
            if let Some(region) = file.regions.first_mut() {
                region.show_preview();
            }
        }
    }
    for file in &mut *files {
        if file.shown {
            for region in file.regions.iter_mut().skip(1) {
                if reserve(&mut bytes_left, region.preview_bytes() + 1) {
                    region.show_preview();
                }
            }
        } else if reserve(&mut bytes_left, file.heading_bytes()) {
            file.shown = true;
        }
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
                .filter(|line| !line.shown)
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
            for line in region.lines.iter_mut().filter(|line| !line.shown) {
                line.shown = reserve(&mut spare, line.text.len());
            }
        }
        bytes_left -= share - spare;
    }
}

pub(super) fn render_conflicts(
    header: &str,
    mut files: Vec<FileSection>,
) -> (String, Option<ListEnvelope>) {
    let mut output = clip_heading(header);
    let remaining = MAX_DISPLAY_CONFLICT_BYTES.saturating_sub(output.len());
    let full = files.iter().map(FileSection::full_bytes).sum::<usize>() <= remaining;
    if !full {
        select_conflict_lines(&mut files, remaining);
    }
    let (mut shown, mut total) = (0, 0);
    let body_start = output.len();
    for file in &files {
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
