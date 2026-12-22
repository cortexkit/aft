use std::path::Path;

use super::inventory::InspectInventory;
use crate::cache_freshness::{self, SourceStamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributionFreshness {
    Fresh {
        metadata_changed: bool,
        freshness: SourceStamp,
    },
    Stale,
    Deleted,
}

impl ContributionFreshness {
    pub fn is_fresh(self) -> bool {
        matches!(self, ContributionFreshness::Fresh { .. })
    }

    pub fn freshness(self) -> Option<SourceStamp> {
        match self {
            ContributionFreshness::Fresh { freshness, .. } => Some(freshness),
            ContributionFreshness::Stale | ContributionFreshness::Deleted => None,
        }
    }
}

pub fn verify_contribution_file(
    path: &Path,
    cached: impl Into<SourceStamp>,
) -> ContributionFreshness {
    let cached = cached.into();
    let Ok(metadata) = std::fs::metadata(path) else {
        return ContributionFreshness::Deleted;
    };
    if cached.matches_metadata(&metadata) {
        return ContributionFreshness::Fresh {
            metadata_changed: false,
            freshness: cached,
        };
    }
    if cached.size != metadata.len() {
        return ContributionFreshness::Stale;
    }
    match cache_freshness::hash_file_if_small(path, metadata.len()) {
        Ok(Some(hash)) if hash == cached.content_hash => ContributionFreshness::Fresh {
            metadata_changed: true,
            freshness: SourceStamp::new(&metadata, hash),
        },
        _ => ContributionFreshness::Stale,
    }
}

/// [`verify_contribution_file`] for a request whose opening census read the
/// file's state moments ago: a match with it needs no second stat, because the
/// request's closing census finds any later change. Anything else is checked on
/// disk.
pub(super) fn verify_contribution_in_census(
    census: Option<&InspectInventory>,
    path: &Path,
    cached: &SourceStamp,
) -> ContributionFreshness {
    if census
        .and_then(|census| census.stamp(path))
        .is_some_and(|current| cached.matches_state(current))
    {
        return ContributionFreshness::Fresh {
            metadata_changed: false,
            freshness: *cached,
        };
    }
    verify_contribution_file(path, cached)
}

pub fn contribution_is_fresh(path: &Path, cached: impl Into<SourceStamp>) -> bool {
    verify_contribution_file(path, cached).is_fresh()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A check that finds only new times renews the stamp. An edit during that
    /// check must not be renewed with it.
    #[test]
    fn renewed_stamp_describes_the_file_before_it_was_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ts");
        std::fs::write(&path, "old").unwrap();
        let stamp = SourceStamp::collect(&path).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1, 0)).unwrap();
        let edited = path.clone();
        cache_freshness::after_next_hash_for_test(move || {
            std::fs::write(edited, "edited").unwrap();
        });
        let renewed = verify_contribution_file(&path, stamp).freshness().unwrap();
        assert_ne!(renewed, stamp);
        assert_eq!(
            verify_contribution_file(&path, renewed),
            ContributionFreshness::Stale
        );
    }
}
