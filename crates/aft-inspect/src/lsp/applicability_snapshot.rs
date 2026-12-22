//! Packed path and producer indexes for a completed applicability walk.

use super::applicability_cache::PathState;
use super::registry::ServerKind;
use super::roots::ServerKey;
use aft_store::heap::{HeapBytes, Seen};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub(super) type InspectFileMap = HashMap<PathBuf, Vec<ServerKey>>;
type PathId = u32;
type Identity = (u64, u64);

#[derive(Default)]
pub(super) struct WatchInputs {
    pub(super) dependencies: HashMap<PathBuf, PathState>,
    pub(super) inputs: HashSet<PathBuf>,
    pub(super) directories: HashSet<PathBuf>,
    pub(super) identities: HashSet<Identity>,
}

#[derive(Debug)]
struct PathTable {
    root: PathBuf,
    bytes: Box<[u8]>,
    offsets: Box<[usize]>,
    relative_count: usize,
}

impl PathTable {
    fn new<'p>(
        root: &Path,
        paths: impl Iterator<Item = &'p Path>,
    ) -> (Self, HashMap<&'p Path, PathId>) {
        let mut ids: HashMap<_, _> = paths.map(|path| (path, 0)).collect();
        let key = |path: &'p Path| match path.strip_prefix(root) {
            Ok(relative) => (false, relative),
            Err(_) => (true, path),
        };
        let mut ordered: Vec<_> = ids.keys().map(|&path| (key(path), path)).collect();
        ordered.sort_unstable_by_key(|&(key, _)| key);
        let mut bytes = Vec::new();
        let mut offsets = Vec::with_capacity(ordered.len() + 1);
        let mut relative_count = 0;
        for ((external, path), original) in ordered {
            ids.insert(original, id(offsets.len()));
            relative_count += usize::from(!external);
            offsets.push(bytes.len());
            bytes.extend_from_slice(path.as_os_str().as_encoded_bytes());
        }
        offsets.push(bytes.len());
        (
            Self {
                root: root.into(),
                bytes: bytes.into_boxed_slice(),
                offsets: offsets.into_boxed_slice(),
                relative_count,
            },
            ids,
        )
    }

    fn stored(&self, index: usize) -> &Path {
        let bytes = &self.bytes[self.offsets[index]..self.offsets[index + 1]];
        // SAFETY: Each offset bounds a complete OsStr encoding copied from
        // this process. No path is changed, split or decoded as UTF-8.
        Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(bytes) })
    }

    fn full(&self, index: PathId) -> Cow<'_, Path> {
        let index = index as usize;
        let path = self.stored(index);
        if index >= self.relative_count {
            Cow::Borrowed(path)
        } else if path.as_os_str().is_empty() {
            Cow::Borrowed(&self.root)
        } else {
            Cow::Owned(self.root.join(path))
        }
    }

    fn lookup(&self, path: &Path) -> Option<PathId> {
        let (mut lo, mut hi, key) = match path.strip_prefix(&self.root) {
            Ok(relative) => (0, self.relative_count, relative),
            Err(_) => (self.relative_count, self.offsets.len() - 1, path),
        };
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.stored(mid).cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(id(mid)),
            }
        }
        None
    }
}

fn id(index: usize) -> u32 {
    index.try_into().expect("applicability walk IDs fit in u32")
}

#[derive(Debug)]
struct Producer {
    kind: ServerKind,
    root: PathId,
    count: usize,
    source_example: Option<PathId>,
}

/// One path table shared by watcher queries and the file-to-producer index.
#[derive(Debug)]
pub(super) struct CompactSnapshot {
    paths: PathTable,
    dependencies: Box<[(PathId, PathState)]>,
    inputs: Box<[PathId]>,
    directories: Box<[PathId]>,
    identities: Box<[Identity]>,
    files: Box<[(PathId, u32)]>,
    associations: Box<[u32]>,
    producers: Box<[Producer]>,
}

impl CompactSnapshot {
    pub(super) fn new(root: &Path, watch: &WatchInputs, files: &InspectFileMap) -> Self {
        let paths = watch
            .dependencies
            .keys()
            .chain(&watch.inputs)
            .chain(&watch.directories)
            .chain(files.keys())
            .chain(files.values().flatten().map(|key| &key.root))
            .map(PathBuf::as_path);
        let (paths, ids) = PathTable::new(root, paths);
        let sorted = |set: &HashSet<PathBuf>| {
            let mut ids: Vec<_> = set.iter().map(|path| ids[path.as_path()]).collect();
            ids.sort_unstable();
            ids.into_boxed_slice()
        };
        let mut dependencies: Vec<_> = watch
            .dependencies
            .iter()
            .map(|(path, state)| (ids[path.as_path()], *state))
            .collect();
        dependencies.sort_unstable_by_key(|entry| entry.0);
        let mut identities: Vec<_> = watch.identities.iter().copied().collect();
        identities.sort_unstable();

        let mut producer_ids = HashMap::new();
        let mut producers = Vec::<Producer>::new();
        let mut unsorted_associations = Vec::new();
        let mut rows: Vec<_> = files
            .iter()
            .map(|(file, keys)| {
                let file_id = ids[file.as_path()];
                let start = unsorted_associations.len();
                let mut is_source = None;
                for key in keys {
                    let producer = *producer_ids.entry(key).or_insert_with(|| {
                        let index = id(producers.len());
                        producers.push(Producer {
                            kind: key.kind.clone(),
                            root: ids[key.root.as_path()],
                            count: 0,
                            source_example: None,
                        });
                        index
                    });
                    let entry = &mut producers[producer as usize];
                    entry.count += 1;
                    if entry.source_example.is_none()
                        && *is_source.get_or_insert_with(|| !is_test_tree(root, file))
                    {
                        entry.source_example = Some(file_id);
                    }
                    unsorted_associations.push(producer);
                }
                (file_id, start..unsorted_associations.len())
            })
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        let mut associations = Vec::with_capacity(unsorted_associations.len());
        let files = rows
            .into_iter()
            .map(|(file, producers)| {
                let start = id(associations.len());
                associations.extend_from_slice(&unsorted_associations[producers]);
                (file, start)
            })
            .collect();
        Self {
            paths,
            dependencies: dependencies.into_boxed_slice(),
            inputs: sorted(&watch.inputs),
            directories: sorted(&watch.directories),
            identities: identities.into_boxed_slice(),
            files,
            associations: associations.into_boxed_slice(),
            producers: producers.into_boxed_slice(),
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        // Boxed slices have no spare capacity. Arc's two counters are in the
        // same allocation as the snapshot and are shared by all returned walks.
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + self.paths.root.capacity()
            + self.paths.bytes.len()
            + size_of_val(&*self.paths.offsets)
            + size_of_val(&*self.dependencies)
            + size_of_val(&*self.inputs)
            + size_of_val(&*self.directories)
            + size_of_val(&*self.identities)
            + size_of_val(&*self.files)
            + size_of_val(&*self.associations)
            + size_of_val(&*self.producers)
            // Kind strings can share allocations with the registry or with the
            // candidates. Charging their length here errs toward eviction.
            + {
                let mut seen = Seen::new();
                self.producers.iter().map(|producer| producer.kind.heap_bytes(&mut seen)).sum::<usize>()
            }
    }

    pub(super) fn dependencies(&self) -> impl Iterator<Item = (Cow<'_, Path>, &PathState)> {
        self.dependencies
            .iter()
            .map(|(index, state)| (self.paths.full(*index), state))
    }

    pub(super) fn dependency_len(&self) -> usize {
        self.dependencies.len()
    }

    pub(super) fn input_len(&self) -> usize {
        self.inputs.len()
    }

    fn contains(&self, ids: &[PathId], path: &Path) -> bool {
        self.paths
            .lookup(path)
            .is_some_and(|id| ids.binary_search(&id).is_ok())
    }

    pub(super) fn contains_input(&self, path: &Path) -> bool {
        self.contains(&self.inputs, path)
    }

    pub(super) fn contains_directory(&self, path: &Path) -> bool {
        self.contains(&self.directories, path)
    }

    pub(super) fn contains_identity(&self, identity: &Identity) -> bool {
        self.identities.binary_search(identity).is_ok()
    }

    pub(super) fn covers_watch_inputs(&self, watch: &WatchInputs) -> bool {
        watch.dependencies.iter().all(|(path, state)| {
            self.paths.lookup(path).is_some_and(|id| {
                self.dependencies
                    .binary_search_by_key(&id, |(id, _)| *id)
                    .is_ok_and(|index| {
                        !state.has_directory_contents()
                            || self.dependencies[index].1.has_directory_contents()
                    })
            })
        }) && watch.inputs.iter().all(|path| self.contains_input(path))
            && watch
                .directories
                .iter()
                .all(|path| self.contains_directory(path))
            && watch
                .identities
                .iter()
                .all(|identity| self.contains_identity(identity))
    }

    pub(super) fn unpack_watch_inputs(&self) -> WatchInputs {
        let paths = |ids: &[PathId]| {
            ids.iter()
                .map(|&id| self.paths.full(id).into_owned())
                .collect()
        };
        WatchInputs {
            dependencies: self
                .dependencies()
                .map(|(path, state)| (path.into_owned(), *state))
                .collect(),
            inputs: paths(&self.inputs),
            directories: paths(&self.directories),
            identities: self.identities.iter().copied().collect(),
        }
    }

    pub(super) fn contains_file(&self, path: &Path) -> bool {
        self.paths
            .lookup(path)
            .is_some_and(|id| self.files.binary_search_by_key(&id, |(id, _)| *id).is_ok())
    }

    fn producer_key(&self, producer: &Producer) -> ServerKey {
        ServerKey {
            kind: producer.kind.clone(),
            root: self.paths.full(producer.root).into_owned(),
        }
    }

    pub(super) fn unpack_files(&self) -> InspectFileMap {
        self.files
            .iter()
            .enumerate()
            .map(|(row, &(file, start))| {
                let end = self
                    .files
                    .get(row + 1)
                    .map_or(self.associations.len(), |&(_, start)| start as usize);
                let keys = self.associations[start as usize..end]
                    .iter()
                    .map(|&id| self.producer_key(&self.producers[id as usize]))
                    .collect();
                (self.paths.full(file).into_owned(), keys)
            })
            .collect()
    }

    pub(super) fn counts(&self) -> HashMap<ServerKey, usize> {
        self.producers
            .iter()
            .map(|producer| (self.producer_key(producer), producer.count))
            .collect()
    }

    pub(super) fn source_examples(&self) -> HashMap<ServerKey, PathBuf> {
        self.producers
            .iter()
            .filter_map(|producer| {
                let example = producer.source_example?;
                Some((
                    self.producer_key(producer),
                    self.paths.full(example).into_owned(),
                ))
            })
            .collect()
    }
}

pub(super) fn is_test_tree(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    crate::inspect::job::is_test_tree_file(&relative)
}
