//! The entries of a symbol cache that a fill left as it loaded them.
//!
//! After a fill nearly every file has an entry with nothing but its content's
//! symbols and its own modification time. Which symbols a file has is the same
//! in every worktree with the same content, so that part is a list whose equal
//! parts the process holds once ([`SharedList`]). Only the times are each
//! checkout's own.

use std::hash::{DefaultHasher, Hash};
use std::sync::Arc;

use aft_store::heap::{HeapBytes, Seen};
use aft_store::names::PathName;
use aft_store::shared_list::{BlockTable, BlocksMemory, ListEntry, SharedList};

use super::{ContentSymbols, Mtime};

/// A file with the symbols of its content, which the process counts once
/// where every checkout's cache finds them.
struct File {
    path: PathName,
    content: Arc<ContentSymbols>,
}

impl PartialEq for File {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.content, &other.content) && self.path == other.path
    }
}

impl ListEntry for File {
    fn path(&self) -> &[u8] {
        &self.path
    }

    fn differs_by(&self, state: &mut DefaultHasher) {
        Arc::as_ptr(&self.content).hash(state);
    }
}

aft_store::heap_bytes_none!(File);

static FILES: BlockTable<File> = BlockTable::new();

/// What the shared parts of all lists take, for the memory census. `None`
/// while another thread uses them.
pub fn memory() -> Option<BlocksMemory> {
    FILES.memory()
}

/// The list is made anew once one in this many of its files is gone. Its
/// shared parts never change, so until then it keeps the symbols of those files
/// too. Doing it for a share of the files, and not for each one, keeps a
/// removal cheap: making the list looks at every file in it.
const GONE_SHARE: usize = 8;

#[derive(Clone, Default)]
pub(super) struct SettledSymbols {
    files: SharedList<File>,
    /// Each file's modification time when it was loaded, in the order of
    /// `files`. [`Mtime::NONE`] marks one whose entry is gone or changed since.
    times: Box<[Mtime]>,
    gone: usize,
}

impl SettledSymbols {
    /// A list of `files`, in path order.
    pub(super) fn of(files: Vec<(PathName, Mtime, Arc<ContentSymbols>)>) -> Self {
        let times = files.iter().map(|(_, time, _)| *time).collect();
        let files = files
            .into_iter()
            .map(|(path, _, content)| File { path, content });
        Self {
            files: SharedList::of(&FILES, files),
            times,
            gone: 0,
        }
    }

    pub(super) fn get(&self, path: &[u8]) -> Option<(Mtime, &Arc<ContentSymbols>)> {
        let position = self.files.position(path).ok()?;
        let time = self.times[position];
        (time != Mtime::NONE).then(|| (time, &self.files[position].content))
    }

    /// Takes the entry of the file at `path` out of the list.
    pub(super) fn remove(&mut self, path: &[u8]) -> Option<(PathName, Mtime, Arc<ContentSymbols>)> {
        let position = self.files.position(path).ok()?;
        let time = std::mem::replace(&mut self.times[position], Mtime::NONE);
        if time == Mtime::NONE {
            return None;
        }
        self.gone += 1;
        let file = &self.files[position];
        let removed = (file.path.clone(), time, Arc::clone(&file.content));
        if self.gone * GONE_SHARE >= self.files.len() {
            *self = Self::of(self.remaining());
        }
        Some(removed)
    }

    /// Whether the list still keeps symbols of files that are gone from it.
    pub(super) fn keeps_gone(&self) -> bool {
        self.gone > 0
    }

    /// Copies of the entries that are not gone, in path order.
    pub(super) fn remaining(&self) -> Vec<(PathName, Mtime, Arc<ContentSymbols>)> {
        self.iter()
            .map(|(name, mtime, content)| (name.clone(), mtime, Arc::clone(content)))
            .collect()
    }

    pub(super) fn len(&self) -> usize {
        self.files.len() - self.gone
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&PathName, Mtime, &Arc<ContentSymbols>)> {
        self.files
            .iter()
            .zip(&self.times)
            .filter(|(_, time)| **time != Mtime::NONE)
            .map(|(file, time)| (&file.path, *time, &file.content))
    }

    #[cfg(test)]
    pub(super) fn shared_with(&self, other: &Self) -> (usize, usize) {
        self.files.shared_blocks(&other.files)
    }

    /// The bytes of what is this checkout's own.
    pub(super) fn own_bytes(&self) -> usize {
        size_of_val::<[Mtime]>(&self.times)
            + self
                .files
                .heap_bytes(&mut Seen::new().leaving_out_process_shared())
    }
}
