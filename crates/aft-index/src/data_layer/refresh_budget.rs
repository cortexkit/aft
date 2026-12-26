//! Decides whether an incremental update is cheaper than a cold build, by
//! the files it has to work on since the call graph was published.
//!
//! Files are counted in two classes, which the log reports apart:
//!
//! - full work: the changed files and every file bound, resolved or traced
//!   again (passes 1-3);
//! - method-call sites only: files whose call sites read a method name a
//!   changed file declares or declared, and whose sites alone are resolved
//!   again (pass 4). Adding a type with a `get` or `new` method reaches
//!   every file that calls a method of that name, often a tenth or more of
//!   a repository.
//!
//! An update always may work on 1,024 files, or a tenth of the parsed files
//! if that is more. The room past that is for sites-only files: the update
//! goes on while its files, each full one counted [`FULL_WORK_WEIGHT`]
//! times, stay within two thirds of the parsed files ([`work_limit`]).
//!
//! The numbers come from `checkout::refresh_cost_measure::merges`, run with
//! no limit and a new engine on histories of AFT and opencode and on Spring
//! Framework, publishing included on both sides:
//!
//! - Time alone would admit far more. In a checkout of 3,200 files, updates
//!   of 150 to 420 changed files with about 1,200 sites-only ones took half
//!   to two thirds of a cold build's CPU. On AFT (9,900 files) 600 full
//!   files took 112 s against 154 s, on opencode (12,500 files) 7,900
//!   sites-only ones 128 s against 276 s.
//! - What ends an update is memory, since one that goes over its ceiling
//!   pays for the cold build as well. A full file takes 0.8 to 0.9 MiB, a
//!   sites-only one about 0.1, on Spring 0.2: a ratio of at least four.
//! - Checkouts under 6,000 files stayed under 710 MiB whatever was changed.
//!   In the large ones, 586 full files and 2,054 sites-only ones took
//!   963 MiB on AFT, and 1,087 with 2,759 took 1,482 MiB, over the ceiling.
//!   Sites-only files alone went over it on Spring from about 4,000.
//!
//! So a few updates admitted here still end at the ceiling. Such an update
//! costs about half a cold build extra, though, while refusing one that would
//! have finished costs half of one or more, and those are far more frequent.

use std::collections::BTreeSet;
use std::fmt;

/// How many files an update may always work on, however small the checkout:
/// routine edits there never rebuild on this count.
const ALWAYS_ADMITTED: usize = 1024;

/// How many sites-only files one file needing full work counts as.
const FULL_WORK_WEIGHT: usize = 4;

/// The files an update of `parsed` files may always work on.
fn always_admitted(parsed: usize) -> usize {
    parsed.div_ceil(10).max(ALWAYS_ADMITTED)
}

/// The weighted files an update of `parsed` files may work on once it is
/// past the files always admitted.
fn work_limit(parsed: usize) -> usize {
    parsed * 2 / 3
}

/// How many of the parsed files, as a share, read a method name that a broad
/// change touches: slightly more than the 24 to 37% that the changes measured
/// in the tests below reached when 80 or more files had changed.
fn likely_method_readers(parsed: usize) -> usize {
    parsed * 2 / 5
}

/// The part of an incremental update that admitted files to its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// The changed paths themselves.
    Changed,
    /// Files whose method-call sites read a method name a changed file
    /// declares or declared.
    MethodReaders,
    /// Files bound again (pass 1).
    Rebind,
    /// Files resolved again (pass 2).
    Resolve,
    /// Files whose dispatch targets are computed again (pass 3).
    Dispatch,
    /// Files whose method-call sites are resolved again (pass 4).
    Sites,
    /// Files whose method rows are worked out again, before the sites that
    /// read them are known.
    Rows,
}

impl Stage {
    const ALL: [Self; 7] = [
        Self::Changed,
        Self::MethodReaders,
        Self::Rebind,
        Self::Resolve,
        Self::Dispatch,
        Self::Sites,
        Self::Rows,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::MethodReaders => "method_readers",
            Self::Rebind => "rebind",
            Self::Resolve => "resolve",
            Self::Dispatch => "dispatch",
            Self::Sites => "sites",
            Self::Rows => "rows",
        }
    }

    /// Whether the stage's files only get their method-call sites resolved
    /// again, or their method rows, which is less work still.
    fn sites_only(self) -> bool {
        matches!(self, Self::MethodReaders | Self::Sites | Self::Rows)
    }
}

/// Why an update gave way to a cold build: what it had admitted by then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RefreshLimit {
    /// The stage whose files went over the limit.
    pub(crate) stage: Stage,
    /// Files worked on: `full` and `sites_only` together.
    pub(crate) invalidated: usize,
    /// How many files are always admitted.
    pub(crate) threshold: usize,
    /// The files with each full one counted [`FULL_WORK_WEIGHT`] times (at
    /// `method_readers`, the changed ones twice that), and the most of that a
    /// refresh past `threshold` may reach.
    pub(crate) work: usize,
    pub(crate) work_limit: usize,
    /// Files needing full work.
    pub(crate) full: usize,
    /// Files needing only their method-call sites resolved again.
    pub(crate) sites_only: usize,
    pub(crate) parsed: usize,
    /// Paths changed since the publication.
    pub(crate) changed: usize,
    /// Each stage's count, and the counts carried over from earlier
    /// refreshes since the publication.
    counts: String,
}

impl fmt::Display for RefreshLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalidated={} threshold={} work={} work_limit={} full={} sites_only={} parsed={} changed={} crossed_at={} admitted: {}; stages after {} did not run, so their files are not counted",
            self.invalidated,
            self.threshold,
            self.work,
            self.work_limit,
            self.full,
            self.sites_only,
            self.parsed,
            self.changed,
            self.stage.name(),
            self.counts,
            self.stage.name()
        )
    }
}

/// For measurement: while set, a budget never refuses, and each budget
/// appends its counts here when it is dropped.
#[cfg(test)]
pub(crate) static RECORD: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

pub(crate) struct RefreshBudget {
    /// Files needing full work.
    files: BTreeSet<String>,
    /// Files admitted for their method-call sites; those also in `files`
    /// count there.
    sites: BTreeSet<String>,
    parsed: usize,
    changed: usize,
    /// How many files each stage added to its class.
    added: [usize; Stage::ALL.len()],
    /// The files each class started with: those earlier refreshes since
    /// the publication worked on.
    seeded: (usize, usize),
    last: Stage,
}

impl RefreshBudget {
    /// A budget over `parsed` files, starting with the files earlier
    /// refreshes since the publication resolved again: `files` in full,
    /// `sites` for their method-call sites only.
    pub(crate) fn new(parsed: usize, files: BTreeSet<String>, sites: BTreeSet<String>) -> Self {
        let seeded = (files.len(), sites.len());
        Self {
            files,
            sites,
            parsed,
            changed: 0,
            added: [0; Stage::ALL.len()],
            seeded,
            last: Stage::Changed,
        }
    }

    /// The most changed files whose update probably stays within the limit in
    /// a checkout of `parsed` files, when they reach as many method readers
    /// as broad changes usually do. An update of more may still finish, and
    /// one of fewer may not: this decides only whether trying is worthwhile.
    pub(crate) fn likely_changes(parsed: usize) -> usize {
        let threshold = always_admitted(parsed);
        let readers = likely_method_readers(parsed);
        // The two ways `check` admits the method readers.
        let within_threshold = threshold.saturating_sub(readers);
        let within_work = work_limit(parsed).saturating_sub(readers) / (2 * FULL_WORK_WEIGHT);
        within_threshold.max(within_work.min(threshold / 2))
    }

    pub(crate) fn set_parsed(&mut self, parsed: usize) -> Result<(), RefreshLimit> {
        self.parsed = parsed;
        self.check(self.last, None)
    }

    /// Whether `changed` paths alone stay within the limit: checked before
    /// anything is extracted or started, so a single watcher batch too large
    /// to refresh never starts an engine.
    pub(crate) fn check_changed(&mut self, changed: usize) -> Result<(), RefreshLimit> {
        self.changed = self.changed.max(changed);
        self.check(Stage::Changed, Some(changed))
    }

    /// Whether `file` was admitted for full work rather than for its
    /// method-call sites only.
    pub(crate) fn full_work(&self, file: &str) -> bool {
        self.files.contains(file)
    }

    fn sites_only(&self) -> usize {
        self.sites
            .iter()
            .filter(|file| !self.files.contains(*file))
            .count()
    }

    /// Checks the files admitted so far, or `changed` files needing full
    /// work instead when given.
    fn check(&self, stage: Stage, changed: Option<usize>) -> Result<(), RefreshLimit> {
        let threshold = always_admitted(self.parsed);
        let (full, sites_only) = match changed {
            Some(changed) => (changed, 0),
            None => (self.files.len(), self.sites_only()),
        };
        let count = full + sites_only;
        // The method readers are admitted before anything is bound, so only
        // the changed files count as full work by then. Expect as many
        // again: resolving AFT's broader merges reached one to two files
        // more for each changed one, and refusing only once those are known
        // had already cost a fifth of the cold build.
        let expected = match stage {
            Stage::MethodReaders => full + self.changed,
            _ => full,
        };
        let work = expected * FULL_WORK_WEIGHT + sites_only;
        let work_limit = work_limit(self.parsed);
        if count <= threshold || (expected <= threshold && work <= work_limit) {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(record) = RECORD.lock().unwrap().as_mut() {
            if !record.iter().any(|entry| entry.starts_with("refused")) {
                record.push(format!(
                    "refused: {} files={count}/{threshold} work={work}/{work_limit}",
                    stage.name()
                ));
            }
            return Ok(());
        }
        Err(RefreshLimit {
            stage,
            invalidated: count,
            threshold,
            work,
            work_limit,
            full: self.files.len(),
            sites_only: self.sites_only(),
            parsed: self.parsed,
            changed: self.changed,
            counts: self.counts(),
        })
    }

    pub(crate) fn include<'a>(
        &mut self,
        stage: Stage,
        files: impl IntoIterator<Item = &'a String>,
    ) -> Result<(), RefreshLimit> {
        let class = if stage.sites_only() {
            &mut self.sites
        } else {
            &mut self.files
        };
        let before = class.len();
        let mut offered = 0;
        for file in files {
            offered += 1;
            class.insert(file.clone());
        }
        self.added[stage as usize] += class.len() - before;
        if stage == Stage::Changed {
            self.changed = self.changed.max(offered);
        }
        self.last = stage;
        self.check(stage, None)
    }

    /// Each class's carried-over count and each stage's.
    fn counts(&self) -> String {
        let mut text = format!(
            "seeded_full={} seeded_sites={}",
            self.seeded.0, self.seeded.1
        );
        for stage in Stage::ALL {
            text.push_str(&format!(" {}={}", stage.name(), self.added[stage as usize]));
        }
        text
    }
}

#[cfg(test)]
impl Drop for RefreshBudget {
    fn drop(&mut self) {
        if let Some(record) = RECORD.lock().unwrap().as_mut() {
            record.push(format!(
                "budget parsed={} full={} sites_only={} {}",
                self.parsed,
                self.files.len(),
                self.sites_only(),
                self.counts()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(prefix: &str, count: usize) -> Vec<String> {
        (0..count).map(|n| format!("{prefix}{n}.ts")).collect()
    }

    /// Both classes count against the files always admitted, each file once
    /// whichever classes admitted it, and the refusal says which stage
    /// crossed and how many files each class held.
    #[test]
    fn both_classes_count_against_one_limit_and_the_refusal_reports_each() {
        let mut budget = RefreshBudget::new(2_000, BTreeSet::new(), BTreeSet::new());
        budget
            .include(Stage::Changed, &names("changed", 1))
            .unwrap();
        let readers = names("reader", 900);
        budget.include(Stage::MethodReaders, &readers).unwrap();
        // Readers resolved in full count once.
        budget.include(Stage::Resolve, &readers[..100]).unwrap();
        let limit = budget
            .include(Stage::Sites, &names("site", 200))
            .unwrap_err();
        assert_eq!(limit.stage, Stage::Sites);
        assert_eq!(limit.threshold, 1024);
        assert_eq!((limit.full, limit.sites_only), (101, 1_000));
        assert_eq!(limit.invalidated, 1_101);
        assert_eq!((limit.work, limit.work_limit), (1_404, 1_333));
        assert_eq!(limit.changed, 1);
        let text = limit.to_string();
        assert!(text.contains("crossed_at=sites"), "{text}");
        assert!(
            text.contains("changed=1 method_readers=900 rebind=0 resolve=100 dispatch=0 sites=200"),
            "{text}"
        );
    }

    /// Files earlier refreshes since the publication worked on count from
    /// the start, in the class each was admitted to.
    #[test]
    fn carried_over_files_count_in_their_class() {
        let full = names("full", 600).into_iter().collect::<BTreeSet<_>>();
        let sites = names("site", 400).into_iter().collect::<BTreeSet<_>>();
        let mut budget = RefreshBudget::new(2_000, full, sites);
        budget.include(Stage::Changed, &names("full", 1)).unwrap();
        assert!(budget.full_work("full0.ts"));
        assert!(!budget.full_work("site0.ts"));
        let limit = budget
            .include(Stage::MethodReaders, &names("new", 30))
            .unwrap_err();
        assert_eq!((limit.full, limit.sites_only), (600, 430));
        assert!(
            limit
                .to_string()
                .contains("seeded_full=600 seeded_sites=400"),
            "{limit}"
        );
    }

    /// The check before anything is extracted counts the changed paths
    /// alone, as it always has.
    #[test]
    fn the_first_check_counts_only_the_changed_paths() {
        let seed = names("earlier", 1_000).into_iter().collect::<BTreeSet<_>>();
        let mut budget = RefreshBudget::new(2_000, seed, BTreeSet::new());
        budget.check_changed(30).unwrap();
        let limit = budget.check_changed(1_025).unwrap_err();
        assert_eq!((limit.stage, limit.invalidated), (Stage::Changed, 1_025));
    }

    #[test]
    fn large_checkouts_admit_one_tenth_of_the_parsed_files() {
        let mut budget = RefreshBudget::new(20_000, BTreeSet::new(), BTreeSet::new());
        budget.check_changed(2_000).unwrap();
        let limit = budget.check_changed(2_001).unwrap_err();
        assert_eq!(limit.threshold, 2_000);
    }

    /// Past the files always admitted, sites-only files are admitted up to
    /// two thirds of the parsed files, and a full one takes the place of four.
    #[test]
    fn a_wide_fan_out_is_admitted_by_what_it_costs_in_a_checkout_of_this_size() {
        // One changed file with readers: by checkout size.
        assert!(refresh(1_000, 1, 1, 1_023).is_ok());
        assert!(refresh(1_500, 1, 1, 1_024).is_err());
        assert!(refresh(1_600, 1, 1, 1_024).is_ok());
        assert!(refresh(9_000, 1, 1, 5_992).is_ok());
        let limit = refresh(9_000, 1, 1, 5_993).unwrap_err();
        assert_eq!((limit.work, limit.work_limit), (6_001, 6_000));
        assert_eq!(limit.stage, Stage::MethodReaders);
        let limit = refresh(9_000, 1, 400, 4_401).unwrap_err();
        assert_eq!((limit.work, limit.work_limit), (6_001, 6_000));
        assert_eq!(limit.stage, Stage::Resolve);
        // The room past the files always admitted is not for full work.
        assert!(refresh(9_000, 1, 1_024, 0).is_ok());
        assert!(refresh(9_000, 1, 1_025, 0).is_err());
    }

    /// Changes as measured with no limit. Those that finished cost less than
    /// a cold build. Those far over the memory ceiling are refused before any
    /// file is bound.
    #[test]
    fn measured_changes_are_refreshed_only_where_that_was_cheaper() {
        for (parsed, changed, full, sites) in [
            // AFT.
            (9_842, 93, 119, 2_629),
            (9_906, 262, 586, 2_371),
            (9_967, 83, 83, 3_453),
            (9_966, 1, 1, 4_108),
            // AFT when it had fewer files.
            (3_220, 1, 1, 1_198),
            (3_224, 91, 91, 1_198),
            (5_223, 1, 1, 2_112),
            // Spring Framework.
            (9_766, 1, 1, 2_770),
            // opencode.
            (12_486, 1, 1, 6_420),
            (12_489, 301, 301, 4_297),
        ] {
            refresh(parsed, changed, full, sites).unwrap();
        }
        // AFT, 1,482 MiB.
        let limit = refresh(9_965, 483, 1_087, 3_608).unwrap_err();
        assert_eq!(limit.stage, Stage::MethodReaders, "{limit}");
    }

    /// The estimate agrees with the check it predicts, and with the measured
    /// changes above.
    #[test]
    fn likely_changes_are_the_most_the_check_would_admit() {
        for parsed in [0, 10, 1_000, 1_500, 3_200, 6_000, 9_965, 12_489, 100_000] {
            let most = RefreshBudget::likely_changes(parsed);
            let admits = |changed| {
                let mut budget = RefreshBudget::new(parsed, BTreeSet::new(), BTreeSet::new());
                budget.include(Stage::Changed, &names("full", changed))?;
                budget.include(
                    Stage::MethodReaders,
                    &names("reader", likely_method_readers(parsed)),
                )
            };
            admits(most).unwrap();
            assert!(admits(most + 1).is_err(), "{parsed} files, {most} changes");
        }
        assert!((262..483).contains(&RefreshBudget::likely_changes(9_965)));
    }

    /// An update of `changed` files whose method names `sites` files read,
    /// and which resolves `full` files in all.
    fn refresh(
        parsed: usize,
        changed: usize,
        full: usize,
        sites: usize,
    ) -> Result<(), RefreshLimit> {
        let mut budget = RefreshBudget::new(parsed, BTreeSet::new(), BTreeSet::new());
        budget.check_changed(changed)?;
        budget.include(Stage::Changed, &names("full", changed))?;
        budget.include(Stage::MethodReaders, &names("reader", sites))?;
        budget.include(Stage::Resolve, &names("full", full))
    }
}
