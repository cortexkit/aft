use icu_properties::{props::Script, CodePointMapData};

use super::{order, ScanMetrics, ScanPage};

pub(crate) const MAX_LINES: usize = 4096;
pub(crate) const MAX_TEXT: usize = 256 << 10;
const KEEP: f32 = 0.3;
const RELIABLE: f32 = 0.5;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Observation {
    pub lines: Vec<order::Line>,
    /// Area of independently detected writing covered by the retained lines.
    pub covered: Option<f64>,
    /// Pieces of that writing that are mostly outside the retained lines.
    pub unread: usize,
}

fn in_range(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

impl Observation {
    pub fn valid(&self) -> bool {
        self.covered.is_none_or(in_range)
            && self.unread <= MAX_LINES
            && self.lines.len() <= MAX_LINES
            && self
                .lines
                .iter()
                .map(|line| line.text.len() + 1)
                .sum::<usize>()
                <= MAX_TEXT
            && self.lines.iter().all(|line| {
                [line.left, line.right, line.bottom, line.top]
                    .into_iter()
                    .all(in_range)
                    && line.left < line.right
                    && line.bottom < line.top
                    && (0.0..=1.0).contains(&line.confidence)
                    && !line.text.trim().is_empty()
                    && !line.text.contains(['\n', '\r'])
                    && crate::normalize::text(&line.text).as_ref() == line.text
            })
    }

    pub fn accepted(&self) -> bool {
        let mut reliable = 0;
        let mut total = 0;
        let mut words = 0;
        let mut mixed = 0;
        let scripts = CodePointMapData::<Script>::new();
        for line in &self.lines {
            let chars = characters(line);
            total += chars;
            if line.confidence >= RELIABLE {
                reliable += chars;
            }
            for word in unicode_segmentation::UnicodeSegmentation::unicode_words(line.text.as_str())
            {
                let mut alphabets = 0u8;
                let letters = word.chars().filter(|ch| ch.is_alphabetic());
                let mut is_word = false;
                for ch in letters {
                    is_word = true;
                    alphabets |= match scripts.get(ch) {
                        Script::Latin => 1,
                        Script::Cyrillic => 2,
                        Script::Greek => 4,
                        _ => 0,
                    };
                }
                words += usize::from(is_word);
                mixed += usize::from(alphabets & 1 != 0 && alphabets & 6 != 0);
            }
        }
        total != 0
            && reliable * 10 >= total * 7
            && mixed * 10 <= words
            && self.covered.is_none_or(|share| share >= 0.75)
    }

    #[cfg(target_os = "macos")]
    fn rotation_score(&self, upright_had_no_shapes: bool) -> Option<usize> {
        if !(upright_had_no_shapes || self.covered.is_some()) || !self.accepted() {
            return None;
        }
        let total: usize = self.lines.iter().map(characters).sum();
        let perfect: usize = self
            .lines
            .iter()
            .filter(|line| line.confidence == 1.0)
            .map(characters)
            .sum();
        (perfect * 10 >= total * 9).then_some(perfect)
    }

    pub fn page(self, turns: u8) -> ScanPage {
        let mut metrics = self.metrics();
        metrics.turns = Some(turns);
        if !self.accepted() {
            return ScanPage::Rejected(metrics);
        }
        let unread = self.unread;
        let lines: Vec<_> = self
            .lines
            .into_iter()
            .filter(|line| line.confidence >= KEEP)
            .collect();
        // The share isn't asked here: the two sets of rectangles never match
        // to the pixel, so it stays below 1 on a page that was read completely.
        let partial = lines.len() < metrics.lines || unread != 0;
        let lines = order::ordered_lines(lines);
        let boxes = lines
            .iter()
            .map(|line| {
                [
                    line.left as f32,
                    (1.0 - line.top) as f32,
                    line.right as f32,
                    (1.0 - line.bottom) as f32,
                ]
            })
            .collect();
        ScanPage::Text {
            text: lines
                .into_iter()
                .map(|line| line.text)
                .collect::<Vec<_>>()
                .join("\n"),
            partial,
            metrics,
            geometry: Some(super::ScanGeometry { turns, boxes }),
        }
    }

    pub(crate) fn metrics(&self) -> ScanMetrics {
        ScanMetrics {
            lines: self.lines.len(),
            lowest: self
                .lines
                .iter()
                .map(|line| line.confidence)
                .min_by(f32::total_cmp),
            covered: self.covered,
            alphanumeric: Some(
                self.lines
                    .iter()
                    .flat_map(|line| line.text.chars())
                    .filter(|ch| ch.is_alphanumeric())
                    .count(),
            ),
            turns: None,
        }
    }
}

fn characters(line: &order::Line) -> usize {
    line.text.chars().filter(|ch| !ch.is_whitespace()).count()
}

#[cfg(target_os = "macos")]
#[derive(Default)]
pub(crate) struct Rotations {
    upright_had_no_shapes: bool,
    best: Option<(usize, u8, Observation)>,
    rejected: Option<(u8, Observation)>,
}

pub(crate) enum Selected {
    Accepted(Observation),
    #[cfg(any(target_os = "linux", windows))]
    Partial(Observation),
    Rejected(ScanMetrics),
}

#[cfg(target_os = "macos")]
impl Rotations {
    /// An accepted upright page needs no rotated alternatives. Otherwise the
    /// other orientations compete by the amount of fully confident text.
    pub fn record(&mut self, turns: u8, observation: Observation) -> bool {
        if turns == 0 {
            self.upright_had_no_shapes = observation.covered.is_none();
            if observation.accepted() {
                self.best = Some((0, turns, observation));
                return true;
            }
        } else if let Some(score) = observation.rotation_score(self.upright_had_no_shapes) {
            if self.best.as_ref().is_none_or(|(best, _, _)| score > *best) {
                self.best = Some((score, turns, observation));
            }
            return false;
        }
        // Keep the first evidence of writing when no orientation qualifies.
        if self
            .rejected
            .as_ref()
            .is_none_or(|(_, old)| old.lines.is_empty() && old.covered.is_none())
        {
            self.rejected = Some((turns, observation));
        }
        false
    }

    pub fn accepted(&self) -> bool {
        self.best.is_some()
    }

    pub fn finish(self) -> Option<(u8, Selected)> {
        self.best
            .map(|(_, turns, observation)| (turns, Selected::Accepted(observation)))
            .or_else(|| {
                self.rejected
                    .map(|(turns, observation)| (turns, Selected::Rejected(observation.metrics())))
            })
    }
}

/// Approximate the union of retained rectangles on the picture's pixel grid,
/// capped to keep worst-case work linear in pixels plus rectangles. Each
/// shape contributes its area, not one vote regardless of size. Also count the
/// shapes that are less than half covered: nobody read those. Writing that was
/// read is covered by more than four fifths, and missed writing not at all.
pub(crate) fn coverage(
    lines: &[order::Line],
    shapes: &[[f64; 4]],
    width: u32,
    height: u32,
) -> (Option<f64>, usize) {
    if shapes.is_empty() {
        return (None, 0);
    }
    let (width, height) = (width.min(1024) as usize, height.min(1024) as usize);
    let stride = width + 1;
    let mut image = vec![0i32; stride * (height + 1)];
    let quantize = |[left, bottom, right, top]: [f64; 4]| {
        let axis = |min: f64, max: f64, side: usize| {
            let first = ((min * side as f64).round() as usize).min(side - 1);
            let last = ((max * side as f64).round() as usize).clamp(first + 1, side);
            (first, last)
        };
        let (x0, x1) = axis(left, right, width);
        let (y0, y1) = axis(bottom, top, height);
        (x0, x1, y0, y1)
    };
    for line in lines.iter().filter(|line| line.confidence >= KEEP) {
        let (x0, x1, y0, y1) = quantize([line.left, line.bottom, line.right, line.top]);
        image[y0 * stride + x0] += 1;
        image[y0 * stride + x1] -= 1;
        image[y1 * stride + x0] -= 1;
        image[y1 * stride + x1] += 1;
    }
    let mut columns = vec![0i32; width];
    for y in 0..height {
        let (mut depth, mut row) = (0, 0);
        // Once the row's difference values have been consumed, replace them
        // with integral values for constant-time rectangle area queries.
        for (x, column) in columns.iter_mut().enumerate() {
            *column += image[y * stride + x];
            depth += *column;
            row += i32::from(depth > 0);
            image[y * stride + x] = row
                + if y == 0 {
                    0
                } else {
                    image[(y - 1) * stride + x]
                };
        }
    }
    let integral = |x: usize, y: usize| {
        if x == 0 || y == 0 {
            0
        } else {
            image[(y - 1) * stride + x - 1]
        }
    };
    let (mut covered, mut total, mut unread) = (0u64, 0u64, 0);
    for &shape in shapes {
        let (x0, x1, y0, y1) = quantize(shape);
        let area = ((x1 - x0) * (y1 - y0)) as u64;
        let inside =
            (integral(x1, y1) + integral(x0, y0) - integral(x0, y1) - integral(x1, y0)) as u64;
        total += area;
        covered += inside;
        unread += usize::from(inside * 2 < area);
    }
    ((total != 0).then(|| covered as f64 / total as f64), unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_coverage_weights_area_and_does_not_count_overlap_twice() {
        let line = |left, right, confidence| order::Line {
            left,
            right,
            bottom: 0.0,
            top: 1.0,
            confidence,
            text: "sample".into(),
        };
        let lines = [
            line(0.0, 0.5, 1.0),
            line(0.25, 0.75, 0.5),
            line(0.75, 1.0, 0.29),
        ];
        assert_eq!(
            coverage(&lines, &[[0.0, 0.0, 1.0, 1.0]], 100, 100),
            (Some(0.75), 0)
        );
        assert_eq!(coverage(&lines, &[], 100, 100), (None, 0));
    }

    #[test]
    fn scan_page_is_partial_only_when_a_piece_of_writing_was_not_read() {
        let page = |shapes: &[[f64; 4]]| {
            let lines = vec![order::Line {
                left: 0.1,
                right: 0.9,
                bottom: 0.8,
                top: 0.9,
                confidence: 1.0,
                text: "sample".into(),
            }];
            let (covered, unread) = coverage(&lines, shapes, 1000, 1000);
            let observation = Observation {
                lines,
                covered,
                unread,
            };
            match observation.page(0) {
                ScanPage::Text { partial, .. } => partial,
                _ => panic!("the page wasn't read"),
            }
        };
        // Slightly larger than the line that was read, as on every real page.
        let read = [0.09, 0.79, 0.91, 0.91];
        assert!(!page(&[read]));
        assert!(page(&[read, [0.1, 0.5, 0.2, 0.52]]));
    }
}
