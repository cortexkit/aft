//! What a read policy says about each member of a checkout, in a few bytes
//! per member.
//!
//! A member is known by a fingerprint of its path and of everything its
//! classification depends on, never by its path itself. A record that
//! changed in any of these has another fingerprint, so it finds no earlier
//! verdict and is examined again.

use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, LazyLock};

use aft_store::checkout::{PathKind, PathRecord};
use aft_store::names::PathName;

/// What is known about one member under one policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Verdict {
    /// Its name may open another file: a link, a file with a second name, or
    /// one replaced since it was recorded. Only a live check can tell.
    Dynamic = 0,
    /// A regular file with one name that no path rule has settled.
    Unsettled = 1,
    Denied = 2,
    Admitted = 3,
}

impl Verdict {
    const PER_BYTE: usize = 4;

    fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0 => Self::Dynamic,
            1 => Self::Unsettled,
            2 => Self::Denied,
            _ => Self::Admitted,
        }
    }
}

/// The verdicts of one view's members under one read policy: eight bytes per
/// member, shared by every policy that settled the same view, and two bits
/// per member for each policy.
#[derive(Debug, Default)]
pub struct MemberVerdicts {
    /// Every member's fingerprint, sorted.
    members: Arc<Vec<u64>>,
    /// Two bits per entry of `members`, in its order.
    verdicts: Box<[u8]>,
}

/// The outcome of [`MemberVerdicts::settle`].
pub struct Settled {
    pub verdicts: MemberVerdicts,
    /// Members to check live on every request, in path order. For some
    /// sessions that is every member.
    pub dynamic: Vec<PathName>,
    /// How many members the policy refuses by path.
    pub denied: usize,
    /// Members whose path cannot be checked at all (not UTF-8).
    pub uncheckable: usize,
}

impl MemberVerdicts {
    /// Whether the request may read the member `record` describes, when its
    /// path alone tells; `None` when it needs a live check or was not a
    /// member of the settled view.
    pub fn get(&self, record: &PathRecord) -> Option<bool> {
        match self.verdict(fingerprint(record))? {
            Verdict::Admitted => Some(true),
            Verdict::Denied => Some(false),
            Verdict::Dynamic | Verdict::Unsettled => None,
        }
    }

    fn verdict(&self, member: u64) -> Option<Verdict> {
        let index = self.members.binary_search(&member).ok()?;
        let bits = self.verdicts[index / Verdict::PER_BYTE] >> (2 * (index % Verdict::PER_BYTE));
        Some(Verdict::from_bits(bits))
    }

    /// Sorts the members `records` of a view into those whose path settles
    /// their verdict and those that need a live check. A member that `self`,
    /// the policy's verdicts for an earlier view, already knows with the same
    /// record is not examined again.
    ///
    /// `regular_with_one_name` returns the paths among the given members that
    /// name a regular file with no other name. `decide` is the policy's
    /// verdict for a path relative to the checkout, or `None` when only a
    /// live check can tell; without a policy no path is settled.
    pub fn settle<'r>(
        &self,
        records: &'r [PathRecord],
        regular_with_one_name: impl FnOnce(&[&'r PathRecord]) -> HashSet<&'r [u8]>,
        decide: Option<impl Fn(&str) -> Option<bool>>,
    ) -> Settled {
        // Members below a linked folder can resolve anywhere.
        let links = records
            .iter()
            .filter(|record| record.kind == PathKind::Symlink)
            .map(|record| record.path.as_slice())
            .collect::<HashSet<_>>();
        let checkable = records
            .iter()
            .filter_map(|record| Some((record, std::str::from_utf8(&record.path).ok()?)))
            .map(|(record, path)| (record, path, fingerprint(record)))
            .collect::<Vec<_>>();
        let mut members = checkable
            .iter()
            .map(|(_, _, member)| *member)
            .collect::<Vec<_>>();
        members.sort_unstable();
        // Two members with one fingerprint cannot be told apart: both are
        // checked live.
        let ambiguous = members
            .windows(2)
            .filter(|pair| pair[0] == pair[1])
            .map(|pair| pair[0])
            .collect::<HashSet<_>>();
        members.dedup();
        members.shrink_to_fit();

        // A member is classified when its record first appears or changes. A
        // regular file replaced by a link is seen as static until the watcher
        // records the change; its symbols were readable when they were
        // indexed, and the new record makes it dynamic.
        let unclassified = checkable
            .iter()
            .filter(|(_, _, member)| self.verdict(*member).is_none())
            .map(|(record, _, _)| *record)
            .collect::<Vec<_>>();
        let classified = regular_with_one_name(&unclassified);

        let mut verdicts = vec![0; members.len().div_ceil(Verdict::PER_BYTE)].into_boxed_slice();
        let mut dynamic = Vec::new();
        let mut denied = 0;
        for &(record, path, member) in &checkable {
            let earlier = if ambiguous.contains(&member) {
                Verdict::Dynamic
            } else {
                self.verdict(member)
                    .unwrap_or(if classified.contains(record.path.as_slice()) {
                        Verdict::Unsettled
                    } else {
                        Verdict::Dynamic
                    })
            };
            let admitted = match (&decide, earlier) {
                (None, _) | (_, Verdict::Dynamic) => None,
                _ if under_link(&record.path, &links) => None,
                (Some(_), Verdict::Admitted) => Some(true),
                (Some(_), Verdict::Denied) => Some(false),
                (Some(decide), Verdict::Unsettled) => decide(path),
            };
            let verdict = match admitted {
                Some(true) => Verdict::Admitted,
                Some(false) => Verdict::Denied,
                None if earlier == Verdict::Dynamic => Verdict::Dynamic,
                None => Verdict::Unsettled,
            };
            match admitted {
                Some(admitted) => denied += usize::from(!admitted),
                None => dynamic.push(record.path.clone()),
            }
            let index = members
                .binary_search(&member)
                .expect("every checkable member is listed");
            verdicts[index / Verdict::PER_BYTE] |=
                (verdict as u8) << (2 * (index % Verdict::PER_BYTE));
        }
        dynamic.shrink_to_fit();
        Settled {
            verdicts: Self {
                members: Arc::new(members),
                verdicts,
            },
            dynamic,
            denied,
            uncheckable: records.len() - checkable.len(),
        }
    }

    /// Use `other`'s member list when it is the same as this one.
    pub(super) fn share_members(&mut self, other: &Self) {
        if self.members == other.members {
            self.members = Arc::clone(&other.members);
        }
    }
}

aft_store::heap_bytes_of_fields!(MemberVerdicts { members, verdicts });

/// Identifies a member by its path and what its classification depends on:
/// its kind, its link target, its content and its file evidence.
///
/// The key is random in each process. Verdicts decide what a session may
/// read, so nobody may be able to prepare a file whose fingerprint equals
/// that of a member already admitted.
fn fingerprint(record: &PathRecord) -> u64 {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    KEY.hash_one((
        &record.path,
        std::mem::discriminant(&record.kind),
        record.link.as_slice(),
        record.content,
        record.stat.file_id,
        record.stat.device,
        record.stat.ctime_ns,
    ))
}

/// Whether a folder above `path` is a linked member.
fn under_link(path: &[u8], links: &HashSet<&[u8]>) -> bool {
    !links.is_empty()
        && path
            .iter()
            .enumerate()
            .any(|(index, byte)| *byte == b'/' && links.contains(&path[..index]))
}

#[cfg(test)]
mod tests;
