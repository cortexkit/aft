//! Rewrites the live part of mostly unread immutable segments. It does not
//! publish checkout states, and a reader of the previous generation retains
//! its lease until it stops using those files.

use super::*;
use aft_store::ids::Generation;
use aft_store::segment::ErrorKind;

pub(super) mod units;
use units::Needed;

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub min_segment: u64,
    pub min_freed: u64,
    pub max_written: u64,
    pub source_batch: u64,
    pub grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            min_segment: 16 << 20,
            min_freed: 64 << 20,
            max_written: 256 << 20,
            // Verify and commit in batches rather than making a family finish
            // checking every victim before any space can be returned.
            source_batch: 1 << 30,
            grace: Duration::from_secs(600),
        }
    }
}

// Below this there is too little space for the header and section tables.
const MIN_REPLACEMENT_ROOM: u64 = 512;

#[derive(Debug)]
pub(super) struct WriteBudget {
    limit: u64,
    pub written: u64,
    pub reserved: u64,
}

impl WriteBudget {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            written: 0,
            reserved: 0,
        }
    }

    pub(super) fn room(&self) -> u64 {
        self.limit - self.written - self.reserved
    }

    pub(super) fn exhausted(&self) -> bool {
        self.room() < MIN_REPLACEMENT_ROOM
    }

    fn finished(&mut self, allowance: u64, len: u64) {
        self.reserved -= allowance;
        self.written += len;
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct NoCleaning {
    pub generation: Generation,
    // A generation can become eligible solely because a segment gets older.
    pub retry_at: Option<u64>,
}

impl NoCleaning {
    pub(super) fn holds(self, generation: Generation, now: SystemTime) -> bool {
        self.generation == generation && self.retry_at.is_none_or(|at| unix_ms(now) < at)
    }
}

pub(super) enum Survey {
    Ready(Plan),
    Empty(Option<u64>),
    Budget,
    Stopped,
}

pub(super) struct Plan {
    cache: Arc<BlockCache>,
    segments: Vec<Arc<Segment>>,
    victims: Vec<Victim>,
    needed: Needed,
    pub bytes_before: u64,
    min_freed: u64,
    pub max_written: u64,
}

#[derive(Debug)]
struct Victim {
    place: usize,
    len: u64,
    live: u64,
}

impl Victim {
    fn freed(&self) -> u64 {
        self.len.saturating_sub(self.live)
    }
}

/// Prefer the most space freed per byte written. Compare ratios exactly;
/// a segment with no live units has only the replacement's fixed overhead.
fn fitting(mut victims: Vec<Victim>, mut room: u64, mut source_room: u64) -> Vec<Victim> {
    victims.sort_unstable_by(|a, b| {
        let score = |a: &Victim, b: &Victim| u128::from(a.freed()) * u128::from(b.live.max(1));
        score(b, a)
            .cmp(&score(a, b))
            .then_with(|| b.freed().cmp(&a.freed()))
            .then_with(|| a.place.cmp(&b.place))
    });
    let mut first = true;
    victims.retain(|victim| {
        // A large segment can still be cleaned on its own.
        let fits = victim.live <= room && (first || victim.len <= source_room);
        if fits {
            room -= victim.live;
            source_room = source_room.saturating_sub(victim.len);
            first = false;
        }
        fits
    });
    victims
}

/// Keep the first `most` victims, and more only until they free enough to be
/// worth a cleaning. New segments may rank before the ones `most` was found with.
fn keep_at_most(victims: &mut Vec<Victim>, most: usize, min_freed: u64) {
    let mut freed = 0;
    let kept = victims
        .iter()
        .enumerate()
        .take_while(|(index, victim)| {
            let keep = *index < most || freed < min_freed;
            freed += victim.freed();
            keep
        })
        .count();
    victims.truncate(kept);
}

#[derive(Debug)]
pub(super) struct Cleaned {
    pub victims: Vec<SegmentId>,
    pub bytes_before: u64,
    pub bytes_written: u64,
    pub bytes_after: u64,
    pub reclaimed: u64,
    pub generation: Generation,
    pub may_continue: bool,
}

pub(super) enum Written {
    Cleaned(Cleaned),
    Busy,
    Stopped,
    TooLarge,
    Budget,
    /// The whole budget of a pass went into a replacement that got too large.
    /// This many victims are left to try with the next pass's budget.
    TooMany(usize),
}

pub(super) fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

pub(super) fn could_free_enough(snapshot: &Snapshot, limits: Limits) -> bool {
    snapshot
        .manifest()
        .segments()
        .iter()
        .filter(|entry| entry.len >= limits.min_segment)
        .map(|entry| entry.len)
        .sum::<u64>()
        >= limits.min_freed
}

pub(super) fn survey(
    snapshot: &Snapshot,
    layer: &DataLayer,
    dir: &Path,
    limits: Limits,
    room: u64,
    most_victims: usize,
    now: SystemTime,
    stop: &dyn Fn() -> bool,
) -> Result<Survey, DataError> {
    if !could_free_enough(snapshot, limits) {
        return Ok(Survey::Empty(None));
    }
    let entries = snapshot.manifest().segments();

    let known = known_sections();
    let cache = Arc::new(BlockCache::new(PASS_CACHE));
    let open = |id| {
        snapshot
            .open_shared_segment(id, &known, &cache)
            .map_err(DataError::store)
    };
    let now = unix_ms(now);
    let grace = u64::try_from(limits.grace.as_millis()).unwrap_or(u64::MAX);
    let mut retry_at = None;
    let mut segments = vec![None; entries.len()];
    let mut candidates = Vec::new();
    for (place, entry) in entries.iter().enumerate() {
        if stop() {
            return Ok(Survey::Stopped);
        }
        if entry.len < limits.min_segment {
            continue;
        }
        let segment = open(entry.id)?;
        if units::can_rewrite(&segment) {
            let eligible = segment.created_unix_ms().saturating_add(grace);
            if now >= eligible {
                candidates.push((place, entry.len));
            } else {
                retry_at = Some(retry_at.map_or(eligible, |at: u64| at.min(eligible)));
            }
        }
        segments[place] = Some(segment);
    }
    if candidates.iter().map(|(_, len)| len).sum::<u64>() < limits.min_freed {
        return Ok(Survey::Empty(retry_at));
    }

    let mut opened = Vec::with_capacity(entries.len());
    for (entry, segment) in entries.iter().zip(segments) {
        if stop() {
            return Ok(Survey::Stopped);
        }
        opened.push(match segment {
            Some(segment) => segment,
            None => open(entry.id)?,
        });
    }
    let family = unread::Family {
        layer,
        dir,
        snapshot,
        stop,
    };
    if !family.learn(&cache)? {
        return Ok(Survey::Stopped);
    }
    let every = family_units::OpenSegments {
        entries: entries.to_vec(),
        opened: opened.iter().cloned().map(Some).collect(),
    };
    let needed = Needed::of(layer, dir, snapshot, &every)?;
    drop(every);
    let mut victims = Vec::new();
    for (place, len) in candidates {
        let held = family_units::Sections::open(&opened[place])?.held();
        let live = units::estimate(&opened[place], held, needed.counts(place));
        if live < len.saturating_sub(live) {
            victims.push(Victim { place, len, live });
        }
    }
    if victims.iter().map(Victim::freed).sum::<u64>() < limits.min_freed {
        return Ok(Survey::Empty(retry_at));
    }
    // Size estimates rank candidates; the writer checks the real costs.
    let mut selected = fitting(victims, room, limits.source_batch);
    keep_at_most(&mut selected, most_victims, limits.min_freed);
    if selected.iter().map(Victim::freed).sum::<u64>() < limits.min_freed {
        return Ok(if room < limits.max_written {
            // A fresh pass might fit the candidates. Do not memoize this result.
            Survey::Budget
        } else {
            Survey::Empty(retry_at)
        });
    }
    // Check even the unread blocks of a victim. Do not repair corruption by
    // guessing which of its bytes are safe to remove. The snapshot pins the
    // verified files without the writer lock.
    for victim in &selected {
        if !opened[victim.place]
            .verify_while(|| !stop())
            .map_err(DataError::store)?
        {
            return Ok(Survey::Stopped);
        }
    }
    Ok(Survey::Ready(Plan {
        cache,
        segments: opened,
        victims: selected,
        needed,
        bytes_before: entries.iter().map(|entry| entry.len).sum(),
        min_freed: limits.min_freed,
        max_written: limits.max_written,
    }))
}

pub(super) fn build_running(layer: &DataLayer, dir: &Path) -> bool {
    layer
        .bound_in(dir)
        .iter()
        .any(|live| live.try_read().map_or(true, |live| live.building))
}

enum Replacement {
    Finished(SegmentId),
    TooLarge,
    Stopped,
}

impl Plan {
    #[cfg(test)]
    pub(super) fn victims(&self) -> usize {
        self.victims.len()
    }

    /// Write what is still read from the segments at `places` into a new one.
    fn write_replacement(
        &self,
        writer: &mut aft_store::family::WriteSession<'_>,
        places: &HashSet<usize>,
        allowance: u64,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Result<Replacement, DataError> {
        let unfinished = |kind: &ErrorKind| match kind {
            ErrorKind::TooLarge { .. } => Some(Replacement::TooLarge),
            ErrorKind::WriteStopped => Some(Replacement::Stopped),
            _ => None,
        };
        let mut pending = writer.create_segment().map_err(DataError::store)?;
        pending.writer().limit_len(allowance);
        pending
            .writer()
            .stop_when(move || Instant::now() >= deadline || checkpoint().is_err());
        let units = self.needed.moved(&self.segments, places)?;
        if let Err(error) = fold::write_units(pending.writer(), &self.segments, units) {
            return unfinished(error.kind()).ok_or_else(|| DataError::store(error));
        }
        if stop() {
            return Ok(Replacement::Stopped);
        }
        match writer.finish_segment(pending) {
            Ok(id) => Ok(Replacement::Finished(id)),
            Err(aft_store::family::FamilyError::Segment(error)) => {
                unfinished(error.kind()).ok_or_else(|| DataError::store(error))
            }
            Err(error) => Err(DataError::store(error)),
        }
    }

    pub(super) fn publish(
        self,
        family: &Family,
        snapshot: Snapshot,
        layer: &DataLayer,
        budget: &mut WriteBudget,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Result<Written, DataError> {
        if stop() {
            return Ok(Written::Stopped);
        }
        if build_running(layer, family.dir()) {
            return Ok(Written::Busy);
        }
        let expected = snapshot.generation();
        let result = disk_retry::family_write_attempt(family, |attempt| {
            let Some(mut writer) = family.try_write().map_err(DataError::store)? else {
                return Ok(Written::Busy);
            };
            if writer.base().generation() != expected
                || writer.has_live_build().map_err(DataError::store)?
                || build_running(layer, family.dir())
            {
                return Ok(Written::Busy);
            }
            if stop() {
                return Ok(Written::Stopped);
            }
            let whole_budget = budget.room() == self.max_written;
            let mut chosen = &self.victims[..];
            let (id, victims, removed, allowance) = loop {
                let removed: u64 = chosen.iter().map(|victim| victim.len).sum();
                // Postings and graph tables don't shrink in proportion to the
                // number of live units. Cap the real output by the space it
                // must give back and the pass's remaining write allowance.
                let worthwhile =
                    (removed.saturating_sub(1) / 2).min(removed.saturating_sub(self.min_freed));
                let allowance = worthwhile.min(self.max_written).min(budget.room());
                if allowance < MIN_REPLACEMENT_ROOM {
                    return Ok(if !budget.exhausted() {
                        Written::TooLarge
                    } else if whole_budget {
                        let freed: u64 = chosen.iter().map(Victim::freed).sum();
                        if freed < self.min_freed {
                            // Nothing smaller is worth a cleaning.
                            Written::TooLarge
                        } else {
                            Written::TooMany(chosen.len())
                        }
                    } else {
                        Written::Budget
                    });
                }
                let places: HashSet<_> = chosen.iter().map(|victim| victim.place).collect();
                // An unfinished write may already have reached its allowance.
                budget.reserved += allowance;
                match self.write_replacement(&mut writer, &places, allowance, deadline, stop)? {
                    Replacement::Finished(id) => break (id, places, removed, allowance),
                    Replacement::Stopped => return Ok(Written::Stopped),
                    Replacement::TooLarge if chosen.len() > 1 => {
                        chosen = &chosen[..chosen.len() / 2];
                    }
                    Replacement::TooLarge => return Ok(Written::TooLarge),
                }
            };
            let (staged, bytes_written) = writer
                .open_staged_segment(id, &known_sections(), Arc::clone(&self.cache))
                .map_err(DataError::store)?;
            budget.finished(allowance, bytes_written);
            if !self
                .needed
                .verify_replacement(&staged, &self.segments, &victims, stop)?
                || stop()
            {
                return Ok(Written::Stopped);
            }
            if build_running(layer, family.dir()) {
                return Ok(Written::Busy);
            }
            let carried =
                self.needed
                    .carried_over(&staged, bytes_written, &self.segments, &victims)?;
            // Close the pending file before the writer renames it. The
            // source files stay open until the old snapshot is released.
            drop(staged);
            #[cfg(test)]
            if std::env::var_os("AFT_CLEANING_CRASH_COPY").as_deref()
                == Some(family.dir().as_os_str())
            {
                std::process::exit(73);
            }
            let victims: Vec<_> = chosen
                .iter()
                .map(|victim| self.segments[victim.place].id())
                .collect();
            let generation = attempt.publish(
                &mut writer,
                &Publication {
                    add_segments: vec![id],
                    remove_segments: victims.clone(),
                    ..Publication::default()
                },
            )?;
            for (state, facts) in carried {
                layer
                    .facts
                    .put(family.dir(), state, state_facts::Fact::Reads(facts));
            }
            drop(self.segments);
            drop(snapshot);
            crate::data_layer::runtime::release_older_generations(family.dir(), generation);
            let (reclaimed, may_continue) = if attempt.next_phase().is_ok() {
                match writer.reclaim() {
                    Ok(report) => (
                        report.freed_bytes,
                        report.outcome != aft_store::family::ReclaimOutcome::WaitingForSpace,
                    ),
                    Err(error) => (0, !matches!(DataError::store(error), DataError::DiskFull)),
                }
            } else {
                (0, false)
            };
            Ok(Written::Cleaned(Cleaned {
                victims,
                bytes_before: self.bytes_before,
                bytes_written,
                bytes_after: self.bytes_before - removed + bytes_written,
                reclaimed,
                generation,
                may_continue,
            }))
        });
        match result {
            Err(DataError::DiskFullWaiting) => Ok(Written::Busy),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_on_victims_still_leaves_enough_to_free() {
        let kept = |most| {
            let mut victims = vec![
                Victim {
                    place: 0,
                    len: 20,
                    live: 0,
                },
                Victim {
                    place: 1,
                    len: 900,
                    live: 100,
                },
                Victim {
                    place: 2,
                    len: 900,
                    live: 200,
                },
            ];
            keep_at_most(&mut victims, most, 64);
            victims.len()
        };
        assert_eq!(kept(1), 2, "the first one alone frees too little");
        assert_eq!(kept(2), 2);
        assert_eq!(kept(usize::MAX), 3);
    }

    #[test]
    fn a_segment_that_does_not_fit_leaves_room_for_smaller_ones() {
        let segment = |place, len, live| Victim { place, len, live };
        let places = |victims: Vec<Victim>, room| {
            let chosen = fitting(victims, room, u64::MAX);
            chosen.iter().map(|victim| victim.place).collect::<Vec<_>>()
        };
        let segments = || {
            vec![
                segment(0, 1 << 27, 1 << 20),
                segment(1, 1 << 30, 50 << 20),
                segment(2, 1 << 28, 2 << 20),
            ]
        };
        assert_eq!(places(segments(), 32 << 20), [2, 0]);
        assert_eq!(places(segments(), 52 << 20), [2, 0]);
        assert_eq!(places(segments(), 1 << 30), [2, 0, 1]);
    }
}
