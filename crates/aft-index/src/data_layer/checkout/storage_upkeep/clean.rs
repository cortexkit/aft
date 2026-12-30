//! Rewrites the live part of mostly unread immutable segments. It does not
//! publish checkout states, and a reader of the previous generation retains
//! its lease until it stops using those files.

use super::*;
use aft_store::ids::Generation;
use aft_store::segment::ErrorKind;

mod units;
use units::{Needed, Sections};

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub min_segment: u64,
    pub min_freed: u64,
    pub max_written: u64,
    pub grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            min_segment: 16 << 20,
            min_freed: 64 << 20,
            max_written: 64 << 20,
            grace: Duration::from_secs(600),
        }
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
    Stopped,
}

#[derive(Debug)]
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

/// The victims that free the most, as long as what is still read of them fits
/// into `room` bytes. One that is too large doesn't stop the smaller ones.
fn fitting(mut victims: Vec<Victim>, mut room: u64) -> Vec<Victim> {
    victims.sort_unstable_by_key(|victim| (std::cmp::Reverse(victim.freed()), victim.place));
    victims.retain(|victim| {
        let fits = victim.live <= room;
        if fits {
            room -= victim.live;
        }
        fits
    });
    victims
}

#[derive(Debug)]
pub(super) struct Cleaned {
    pub victims: Vec<SegmentId>,
    pub bytes_before: u64,
    pub bytes_written: u64,
    pub bytes_after: u64,
    pub reclaimed: u64,
    pub generation: Generation,
}

pub(super) enum Written {
    Cleaned(Cleaned),
    Busy,
    Stopped,
    TooLarge,
}

fn unix_ms(at: SystemTime) -> u64 {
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
    limits: Limits,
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
    let sections = opened
        .iter()
        .map(|segment| Sections::open(segment))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(needed) = Needed::read(snapshot, &sections, stop)? else {
        return Ok(Survey::Stopped);
    };
    let mut victims = Vec::new();
    for (place, len) in candidates {
        let live = sections[place].estimate(needed.counts(place));
        if u128::from(live) * 10 < u128::from(len) {
            victims.push(Victim { place, len, live });
        }
    }
    // The estimate can be too low, so half of the limit stays free for that.
    let selected = fitting(victims, limits.max_written / 2);
    if selected.iter().map(Victim::freed).sum::<u64>() < limits.min_freed {
        return Ok(Survey::Empty(retry_at));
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
    /// Write what is still read from the segments at `places` into a new one.
    fn write_replacement(
        &self,
        writer: &mut aft_store::family::WriteSession<'_>,
        places: &HashSet<usize>,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Result<Replacement, DataError> {
        let unfinished = |kind: &ErrorKind| match kind {
            ErrorKind::TooLarge { .. } => Some(Replacement::TooLarge),
            ErrorKind::WriteStopped => Some(Replacement::Stopped),
            _ => None,
        };
        let mut pending = writer.create_segment().map_err(DataError::store)?;
        pending.writer().limit_len(self.max_written);
        pending
            .writer()
            .stop_when(move || Instant::now() >= deadline || checkpoint().is_err());
        let units = self.needed.moved(places);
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
            // When the replacement gets too large after all, clean fewer
            // segments now. The next pass takes the others.
            let mut chosen = &self.victims[..];
            let (id, victims) = loop {
                let places: HashSet<_> = chosen.iter().map(|victim| victim.place).collect();
                match self.write_replacement(&mut writer, &places, deadline, stop)? {
                    Replacement::Finished(id) => break (id, places),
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
            let removed: u64 = chosen.iter().map(|victim| victim.len).sum();
            if removed.saturating_sub(bytes_written) < self.min_freed {
                return Ok(Written::TooLarge);
            }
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
            drop(self.segments);
            drop(snapshot);
            crate::data_layer::runtime::release_older_generations(family.dir(), generation);
            let reclaimed = if attempt.next_phase().is_ok() {
                writer.reclaim().map_or(0, |report| report.freed_bytes)
            } else {
                0
            };
            Ok(Written::Cleaned(Cleaned {
                victims,
                bytes_before: self.bytes_before,
                bytes_written,
                bytes_after: self.bytes_before - removed + bytes_written,
                reclaimed,
                generation,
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
    fn a_segment_that_does_not_fit_leaves_room_for_smaller_ones() {
        let segment = |place, len, live| Victim { place, len, live };
        let places = |victims: Vec<Victim>, room| {
            let chosen = fitting(victims, room);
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
        assert_eq!(places(segments(), 52 << 20), [1, 2]);
        assert_eq!(places(segments(), 1 << 30), [1, 2, 0]);
    }
}
