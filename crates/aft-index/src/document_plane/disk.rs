use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use aft_store::cache::BlockCache;
use aft_store::family::{Family, Publication, PublishSync, WriteSession};
use aft_store::vector::{VectorSectionsBuilder, VectorSegment, KNOWN};

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreError {
    Busy,
    Damaged,
}

pub(crate) fn damaged(_: impl std::fmt::Debug) -> StoreError {
    StoreError::Damaged
}

pub(super) fn clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(crate) struct Store {
    pub(super) family: Family,
    pub(super) roots: PathBuf,
    blocks: Arc<BlockCache>,
}

impl Store {
    pub(crate) fn open(cache: &Path) -> Result<Self, StoreError> {
        let directory = cache.join(DIRECTORY);
        // AFT's store files, including its vector packs, sit below a private
        // cache directory even when the configured disk is shared.
        aft_base::private_storage::open_dir(cache, &directory).map_err(damaged)?;
        let roots = directory.join("roots");
        aft_base::private_storage::open_dir(&directory, &roots).map_err(damaged)?;
        let family = Family::open(&directory, family_id()).map_err(damaged)?;
        Ok(Self {
            family,
            roots,
            blocks: Arc::new(BlockCache::new(32 << 20)),
        })
    }

    fn path(&self, root: &Path) -> PathBuf {
        let key = Digest128::of(root.as_os_str().as_encoded_bytes());
        self.roots.join(format!("{key}.json"))
    }

    pub(super) fn read(path: &Path) -> Result<Option<Membership>, StoreError> {
        #[cfg(test)]
        aft_base::project_content::record_open(path);
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(damaged(error)),
        };
        let member: Membership = serde_json::from_slice(&bytes).map_err(damaged)?;
        if !member.root.is_absolute()
            || member.passages() > PASSAGES_PER_FOLDER
            || member
                .files
                .keys()
                .any(|path| !crate::document_list::relative_path(path))
        {
            return Err(StoreError::Damaged);
        }
        Ok(Some(member))
    }

    pub(crate) fn membership(&self, root: &Path, model: &str) -> Result<Membership, StoreError> {
        Ok(Self::read(&self.path(root))?
            .filter(|saved| saved.root == root && saved.model == model)
            .unwrap_or_else(|| Membership::new(root.to_path_buf(), model.to_owned())))
    }

    pub(super) fn open_segments(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Vec<SharedSegment>, StoreError> {
        snapshot
            .manifest()
            .segments()
            .iter()
            .map(|entry| {
                snapshot
                    .open_segment(entry.id, &KNOWN, Arc::clone(&self.blocks))
                    .map(Arc::new)
                    .map_err(damaged)
            })
            .collect()
    }

    pub(crate) fn vectors(
        &self,
        membership: Membership,
    ) -> Result<Option<DocumentVectors>, StoreError> {
        let snapshot = self.family.snapshot().map_err(damaged)?;
        let mut segments = Vec::new();
        let mut wanted = None;
        for segment in self.open_segments(&snapshot)?.into_iter().rev() {
            if let Some(model) = VectorSegment::read_model(&segment).map_err(damaged)? {
                if model.name == MODEL
                    && model.revision == membership.model
                    && wanted.as_ref().is_none_or(|wanted| wanted == &model)
                {
                    wanted = Some(model);
                    segments.push(segment);
                }
            }
        }
        let Some(model) = wanted else {
            return Ok(None);
        };
        segments.reverse();
        let index = SharedVectorIndex::build(segments, &model).map_err(damaged)?;
        Ok(Some(DocumentVectors {
            _snapshot: snapshot,
            index,
            membership,
        }))
    }

    pub(crate) fn publish(
        &self,
        root: &Path,
        model: &str,
        updates: Vec<(PathBuf, Option<PreparedFile>)>,
        mut vectors: NewVectors,
        priority: &HashMap<PathBuf, usize>,
        reuse: Option<&DocumentVectors>,
    ) -> Result<Membership, StoreError> {
        // Membership and vector updates have a common lock. Re-open the root's
        // current membership under it so another process's update is not lost.
        let mut writer = self
            .family
            .try_write()
            .map_err(damaged)?
            .ok_or(StoreError::Busy)?;
        let mut membership = self.membership(root, model)?;
        let updated: Vec<_> = updates
            .iter()
            .filter_map(|(_, file)| file.as_ref())
            .flat_map(|file| file.passages.iter().copied())
            .collect();
        for (path, file) in updates {
            if let Some(file) = file {
                membership.files.insert(path, file);
            } else {
                membership.files.remove(&path);
            }
        }
        if membership.passages() > PASSAGES_PER_FOLDER {
            let mut files: Vec<_> = membership.files.iter_mut().collect();
            files.sort_unstable_by_key(|(path, _)| {
                priority.get(*path).copied().unwrap_or(usize::MAX)
            });
            let mut left = PASSAGES_PER_FOLDER;
            for (_, file) in files {
                file.passages.truncate(left);
                left -= file.passages.len();
            }
        }
        if let Some(reuse) =
            reuse.filter(|view| view._snapshot.generation() != writer.base().generation())
        {
            // A cleaner may have removed an old unreferenced row while this
            // round was reusing it for a moved file. The round's lease keeps
            // the old row readable so we can publish it again without embedding.
            let current = self.vectors(membership.clone())?;
            let missing = current
                .as_ref()
                .map_or_else(|| updated.clone(), |current| current.missing(&updated));
            for key in missing {
                if let std::collections::hash_map::Entry::Vacant(slot) = vectors.entry(key) {
                    if let Some(vector) = reuse.existing_vector(key) {
                        slot.insert(vector);
                    }
                }
            }
        }
        if let Some(dimensions) = vectors.values().next().map(Vec::len) {
            let identity = identity(model, dimensions).ok_or(StoreError::Damaged)?;
            let mut builder = VectorSectionsBuilder::new(identity).map_err(damaged)?;
            for (key, vector) in &vectors {
                builder.add_vector(key.text(), vector).map_err(damaged)?;
            }
            Self::replace(&mut writer, Some(builder), Vec::new())?;
        }
        membership.used_ms = clock_ms();
        let bytes = serde_json::to_vec(&membership).map_err(damaged)?;
        atomic_write(
            &self.path(root),
            &bytes,
            AtomicWriteDurability::FileAndDirectory,
        )
        .map_err(damaged)?;
        Ok(membership)
    }

    pub(super) fn replace(
        writer: &mut WriteSession<'_>,
        builder: Option<VectorSectionsBuilder>,
        remove_segments: Vec<aft_store::ids::SegmentId>,
    ) -> Result<(), StoreError> {
        let mut add_segments = Vec::new();
        if let Some(builder) = builder {
            let mut pending = writer.create_segment().map_err(damaged)?;
            builder.write(pending.writer()).map_err(damaged)?;
            add_segments.push(writer.finish_segment(pending).map_err(damaged)?);
        }
        let result = writer
            .publish(&Publication {
                add_segments,
                remove_segments,
                ..Publication::default()
            })
            .map_err(damaged)?;
        if result.sync != PublishSync::Synced {
            return Err(StoreError::Damaged);
        }
        Ok(())
    }
}
