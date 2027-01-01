use std::collections::HashSet;
use std::time::Duration;

use aft_store::vector::{VectorSectionsBuilder, VectorSegment};

use super::disk::{clock_ms, damaged};
use super::*;

// A moved file can be rediscovered by another checkout before the old path
// is surveyed. Give newly written packs time to acquire all their memberships.
const FRESH_MS: u64 = 60 * 60 * 1000;

impl Store {
    pub(crate) fn clean(&self, checkout_retention: Duration) -> Result<(), StoreError> {
        self.clean_at(checkout_retention, clock_ms())
    }

    pub(super) fn clean_at(
        &self,
        checkout_retention: Duration,
        now: u64,
    ) -> Result<(), StoreError> {
        let cutoff = now.saturating_sub(
            checkout_retention
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
        let mut writer = self
            .family
            .try_write()
            .map_err(damaged)?
            .ok_or(StoreError::Busy)?;
        let mut lives: HashMap<String, HashSet<TextDigest>> = HashMap::new();
        for path in std::fs::read_dir(&self.roots).map_err(damaged)? {
            let path = path.map_err(damaged)?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(membership) = Self::read(&path)? else {
                continue;
            };
            let absent = membership
                .root
                .parent()
                .is_some_and(|parent| parent.is_dir())
                && std::fs::symlink_metadata(&membership.root)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if absent || membership.used_ms < cutoff {
                std::fs::remove_file(path).map_err(damaged)?;
                continue;
            }
            lives.entry(membership.model).or_default().extend(
                membership
                    .files
                    .into_values()
                    .flat_map(|file| file.passages.into_iter().map(PassageKey::text)),
            );
        }
        let snapshot = self.family.snapshot().map_err(damaged)?;
        let segments = self.open_segments(&snapshot)?;
        for segment in segments {
            if now.saturating_sub(segment.created_unix_ms()) < FRESH_MS {
                continue;
            }
            let Some(vectors) = VectorSegment::open(&segment).map_err(damaged)? else {
                return Err(StoreError::Damaged);
            };
            let texts = vectors.texts().map_err(damaged)?;
            let keeps = lives.get(&vectors.model().revision);
            if keeps.is_some_and(|keeps| texts.iter().all(|text| keeps.contains(text))) {
                continue;
            }
            let mut builder = None;
            if let Some(keeps) = keeps {
                let mut retained =
                    VectorSectionsBuilder::new(vectors.model().clone()).map_err(damaged)?;
                for (ordinal, text) in texts.into_iter().enumerate() {
                    if keeps.contains(&text) {
                        let vector = vectors.vector(ordinal as u32).map_err(damaged)?;
                        retained.add_vector(text, &vector).map_err(damaged)?;
                    }
                }
                if retained.vectors() != 0 {
                    builder = Some(retained);
                }
            }
            Self::replace(&mut writer, builder, vec![segment.id()])?;
        }
        drop(snapshot);
        writer.reclaim().map_err(damaged)?;
        Ok(())
    }
}
