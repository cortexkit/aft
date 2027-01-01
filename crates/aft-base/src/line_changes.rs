use std::ops::Range;

/// A resolved replacement, in zero-based half-open line coordinates of the
/// original and resulting texts. Lines between changes retain their identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LineChange {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

/// Build changes by visiting known retained lines in order, never by comparing
/// duplicate text to guess which line was kept.
#[derive(Default)]
pub struct LineChanges {
    old: usize,
    new: usize,
    changes: Vec<LineChange>,
}

impl LineChanges {
    pub fn keep(&mut self, old: usize, new: usize) {
        self.keep_run(old, new, 1);
    }

    pub fn keep_run(&mut self, old: usize, new: usize, count: usize) {
        if count == 0 {
            return;
        }
        self.add(old, new);
        self.old = old + count;
        self.new = new + count;
    }

    pub fn finish(mut self, old: usize, new: usize) -> Vec<LineChange> {
        self.add(old, new);
        self.changes
    }

    fn add(&mut self, old: usize, new: usize) {
        debug_assert!(old >= self.old && new >= self.new);
        if self.old != old || self.new != new {
            self.changes.push(LineChange {
                old: self.old..old,
                new: self.new..new,
            });
        }
    }
}
