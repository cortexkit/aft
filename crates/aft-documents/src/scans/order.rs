/// A recognised text line in Vision's lower-left, unit-square coordinates.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Line {
    pub left: f64,
    pub right: f64,
    pub bottom: f64,
    pub top: f64,
    pub text: String,
    pub confidence: f32,
}

pub(crate) fn ordered_lines(mut lines: Vec<Line>) -> Vec<Line> {
    // Sort from the top of the page. A separate row pass can compare nearby
    // baselines with a tolerance without giving sort a non-transitive order.
    lines.sort_by(|a, b| b.top.total_cmp(&a.top).then(a.left.total_cmp(&b.left)));
    let Some(gutter) = gutter(&lines) else {
        return rows(lines);
    };

    let mut result = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    for line in lines {
        if line.right <= gutter {
            left.push(line);
        } else if line.left >= gutter {
            right.push(line);
        } else {
            // A full-width line (for example a heading) is a break in the
            // columns rather than the first line of the left column.
            result.extend(rows(std::mem::take(&mut left)));
            result.extend(rows(std::mem::take(&mut right)));
            result.push(line);
        }
    }
    result.extend(rows(left));
    result.extend(rows(right));
    result
}

fn rows(mut lines: Vec<Line>) -> Vec<Line> {
    let mut start = 0;
    while let Some(first) = lines.get(start) {
        let tolerance = (first.top - first.bottom) * 0.35;
        let end = start + lines[start..].partition_point(|line| first.top - line.top <= tolerance);
        let end = end.max(start + 1);
        lines[start..end].sort_by(|a, b| a.left.total_cmp(&b.left));
        start = end;
    }
    lines
}

#[cfg(test)]
fn reading_order(lines: Vec<Line>) -> Vec<String> {
    ordered_lines(lines)
        .into_iter()
        .map(|line| line.text)
        .collect()
}

fn gutter(lines: &[Line]) -> Option<f64> {
    let mut best = None;
    // A two-column page has a gap partway across and several rows on both
    // sides at the same heights. A short indented paragraph alone isn't a
    // second column. Sample at fixed positions to keep work linear in lines.
    for step in 20u32..=80 {
        let cut = f64::from(step) / 100.0;
        let mut left = Band::default();
        let mut right = Band::default();
        let mut crosses = 0;
        for line in lines {
            if line.right < cut - 0.02 {
                left.add(line);
            } else if line.left > cut + 0.02 {
                right.add(line);
            } else {
                crosses += 1;
            }
        }
        let overlap = left.top.min(right.top) - left.bottom.max(right.bottom);
        let both = left.count.min(right.count);
        if both >= 2 && crosses < both && overlap >= 0.04 {
            let score = (both, usize::MAX - crosses, 100 - step.abs_diff(50));
            if best.is_none_or(|(old, _)| score > old) {
                best = Some((score, cut));
            }
        }
    }
    best.map(|(_, cut)| cut)
}

struct Band {
    count: usize,
    top: f64,
    bottom: f64,
}

impl Default for Band {
    fn default() -> Self {
        Self {
            count: 0,
            top: 0.0,
            bottom: 1.0,
        }
    }
}

impl Band {
    fn add(&mut self, line: &Line) {
        self.count += 1;
        self.top = self.top.max(line.top);
        self.bottom = self.bottom.min(line.bottom);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, left: f64, right: f64, top: f64) -> Line {
        Line {
            text: text.into(),
            left,
            right,
            top,
            bottom: top - 0.04,
            confidence: 1.0,
        }
    }

    #[test]
    fn scan_order_keeps_columns_and_full_width_title() {
        let lines = vec![
            line("Birch", 0.1, 0.35, 0.8),
            line("Eastern shore", 0.55, 0.9, 0.70),
            line("The river basin", 0.1, 0.9, 0.95),
            line("Maple", 0.55, 0.80, 0.81),
            line("Western ridge", 0.1, 0.42, 0.71),
        ];
        assert_eq!(
            reading_order(lines),
            [
                "The river basin",
                "Birch",
                "Western ridge",
                "Maple",
                "Eastern shore"
            ]
        );
    }

    #[test]
    fn scan_order_does_not_make_an_indented_paragraph_a_column() {
        let lines = vec![
            line("Begin", 0.12, 0.35, 0.8),
            line("Indented next", 0.59, 0.82, 0.72),
            line("End", 0.12, 0.30, 0.4),
        ];
        assert_eq!(reading_order(lines), ["Begin", "Indented next", "End"]);
    }
}
