//! The line numbers a scan was asked for.

/// Line numbers kept as ranges. A request may name an end far past the end of
/// the file, and such a range takes no more room than a short one.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LineSet {
    /// First and last line of each range, in order. Ranges neither overlap nor
    /// touch, so that equal sets have equal ranges.
    ranges: Vec<(usize, usize)>,
}

impl LineSet {
    pub fn range(first: usize, last: usize) -> Self {
        if first > last {
            return Self::default();
        }
        Self {
            ranges: vec![(first, last)],
        }
    }

    pub fn contains(&self, line: usize) -> bool {
        let after = self.ranges.partition_point(|(first, _)| *first <= line);
        after > 0 && line <= self.ranges[after - 1].1
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// How many ranges the set is kept as.
    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    pub fn extend(&mut self, other: &Self) {
        self.ranges.extend_from_slice(&other.ranges);
        self.join();
    }

    fn join(&mut self) {
        self.ranges.sort_unstable();
        self.ranges.dedup_by(|(first, last), (_, joined)| {
            let touches = *first <= joined.saturating_add(1);
            if touches {
                *joined = (*joined).max(*last);
            }
            touches
        });
    }
}

impl FromIterator<usize> for LineSet {
    fn from_iter<I: IntoIterator<Item = usize>>(lines: I) -> Self {
        let mut set = Self {
            ranges: lines.into_iter().map(|line| (line, line)).collect(),
        };
        set.join();
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_ranges_that_overlap_or_touch() {
        let mut set: LineSet = [7, 3, 1, 2, 2].into_iter().collect();
        assert_eq!(set.ranges, [(1, 3), (7, 7)]);
        set.extend(&LineSet::range(4, 5));
        set.extend(&LineSet::range(7, usize::MAX));
        assert_eq!(set.ranges, [(1, 5), (7, usize::MAX)]);
        let held = [0, 1, 5, 6, 7, usize::MAX].map(|line| set.contains(line));
        assert_eq!(held, [false, true, true, false, true, true]);
        assert!(LineSet::range(2, 1).is_empty());
    }
}
