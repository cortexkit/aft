//! Physical storage and cleanup for the opaque per-root lists owned by the index.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};

use aft_base::atomic_replace::{atomic_replace_with_hooks, ReplaceHooks, ReplaceSync};
use aft_base::cache_location::{pin_cache_child_directory, refuse_durable_cache_write};
use aft_base::pinned_dir::PinnedDir;
use aft_base::private_storage;
use aft_store::Digest128;

#[cfg(test)]
mod tests;

// Passage counts include headings and authored markers without body text.
// Older lists counted neither and would skew search scores after an upgrade.
const MAGIC: &[u8] = b"AFT Document List 3\n";
const MAX_BYTES: u64 = 128 << 20;
const MAX_ROOT_BYTES: u64 = 64 << 10;

fn name(root: &Path) -> String {
    Digest128::of(root.as_os_str().as_encoded_bytes()).to_string()
}

fn read_root(input: &mut impl BufRead) -> io::Result<PathBuf> {
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(io::Error::other("unrecognized document list"));
    }
    let mut root = Vec::new();
    input.take(MAX_ROOT_BYTES).read_until(b'\n', &mut root)?;
    if root.last() != Some(&b'\n') {
        return Err(io::Error::other("missing document list root"));
    }
    Ok(serde_json::from_slice(&root)?)
}

pub fn load(cache: &Path, root: &Path) -> Option<Vec<u8>> {
    let dir = pin_cache_child_directory(&cache.join("documents/lists")).ok()?;
    let file = dir.open_file(OsStr::new(&name(root)), false).ok()?;
    if file.metadata().ok()?.len() > MAX_BYTES {
        return None;
    }
    let mut input = BufReader::new(file.take(MAX_BYTES + 1));
    if read_root(&mut input).ok()? != root {
        return None;
    }
    let mut digest = [0; Digest128::LEN];
    input.read_exact(&mut digest).ok()?;
    let mut payload = Vec::new();
    input.read_to_end(&mut payload).ok()?;
    (input.get_ref().limit() > 0 && Digest128::of(&payload).as_bytes() == &digest)
        .then_some(payload)
}

type Destination = (PathBuf, PathBuf);
type Publications = HashMap<Destination, Weak<Mutex<u64>>>;
static PUBLICATIONS: LazyLock<Mutex<Publications>> = LazyLock::new(Mutex::default);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Reserve a generation when taking the snapshot, before staging its bytes.
/// Only overlapping publications need to share the last published generation.
pub struct Publication {
    destination: Destination,
    latest: Arc<Mutex<u64>>,
    generation: u64,
}

impl Publication {
    pub fn reserve(cache: &Path, root: &Path) -> Self {
        let destination = (cache.to_path_buf(), root.to_path_buf());
        let mut publications = PUBLICATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = publications
            .get(&destination)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let latest = Arc::new(Mutex::new(0));
                publications.retain(|_, entry| entry.strong_count() != 0);
                publications.insert(destination.clone(), Arc::downgrade(&latest));
                latest
            });
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        Self {
            destination,
            latest,
            generation,
        }
    }

    pub fn publish(&self, payload: &[u8]) -> io::Result<()> {
        publish(self, payload)
    }
}

struct PublishInOrder<'a> {
    publication: &'a Publication,
    held: Option<MutexGuard<'a, u64>>,
}

impl ReplaceHooks for PublishInOrder<'_> {
    fn sync_file(&mut self, file: &File, _: &Path) -> io::Result<()> {
        file.sync_all()
    }

    fn before_rename(&mut self) {}

    fn check_before_rename(&mut self) -> io::Result<()> {
        let latest = self
            .publication
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *latest >= self.publication.generation {
            return Err(io::Error::other(
                "a newer document list is already published",
            ));
        }
        // Keep the generation check and the rename in the same critical section.
        self.held = Some(latest);
        Ok(())
    }

    fn after_rename(&mut self) {
        if let Some(mut latest) = self.held.take() {
            *latest = self.publication.generation;
        }
    }
}

fn publish(publication: &Publication, payload: &[u8]) -> io::Result<()> {
    let (cache, root) = &publication.destination;
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, root)?;
    bytes.push(b'\n');
    if (bytes.len() - MAGIC.len()) as u64 > MAX_ROOT_BYTES
        || (bytes.len() + Digest128::LEN + payload.len()) as u64 > MAX_BYTES
    {
        return Err(io::Error::other("document list exceeds its storage limit"));
    }
    bytes.extend(Digest128::of(payload).as_bytes());
    bytes.extend(payload);
    let dir = cache.join("documents/lists");
    refuse_durable_cache_write(&dir)?;
    private_storage::create_dir_all(&dir)?;
    let dir = pin_cache_child_directory(&dir)?;
    atomic_replace_with_hooks(
        &dir,
        OsStr::new(&name(root)),
        &bytes,
        ReplaceSync::None,
        &mut PublishInOrder {
            publication,
            held: None,
        },
    )
}

pub(crate) fn remove_missing_roots(documents: &PinnedDir) {
    let Ok(lists) = documents.open_dir_at(OsStr::new("lists")) else {
        return;
    };
    let Ok(files) = lists.list_names() else {
        return;
    };
    for file in files {
        let Some(key) = file.to_str().and_then(Digest128::from_hex) else {
            continue;
        };
        let Ok(input) = lists.open_file(&file, false) else {
            continue;
        };
        let Ok(root) = read_root(&mut BufReader::new(input)) else {
            continue;
        };
        if root.is_absolute()
            && Digest128::of(root.as_os_str().as_encoded_bytes()) == key
            && std::fs::metadata(root).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            let _ = lists.remove_file(&file);
        }
    }
}
