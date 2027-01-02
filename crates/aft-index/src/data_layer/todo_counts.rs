use crate::parser::todo_markers::{TodoLanguage, MARKERS};
use aft_store::content::{RecordKey, TodoMarker};
use aft_store::names::PathName;

/// Marker totals without any retained marker text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct TodoCounts {
    #[doc(hidden)]
    pub total: usize,
    #[doc(hidden)]
    pub by_kind: [usize; 5],
}

impl TodoCounts {
    #[doc(hidden)]
    pub fn of(items: &[TodoMarker]) -> Self {
        let mut counts = Self {
            total: items.len(),
            ..Self::default()
        };
        for item in items {
            if let Some(index) = MARKERS.iter().position(|marker| *marker == item.marker) {
                counts.by_kind[index] += 1;
            }
        }
        counts
    }
}

/// One file's TODO markers as a checkout holds them, for the TODO count.
#[derive(Debug)]
#[doc(hidden)]
pub enum PathTodos {
    /// The path is not one of the view's files.
    Absent,
    /// Larger than the count reads.
    TooLarge,
    /// The file has no record: the store neither parses it nor counts its
    /// comments (it is binary, or a C header that is not UTF-8).
    Unrecorded,
    /// Its record, with the TODO markers it holds, if any.
    Recorded(Option<aft_store::content::TodoMarkers>),
    /// The store could not extract the file, so it has no record.
    Unextracted,
    /// Its record is not there to read: the view's state names a record a
    /// build of this extractor version has not written yet, or the file
    /// changed again since the view was taken.
    Missing,
    /// A deferred read could not prove the view's recorded content.
    Changed,
}

/// The record's language and counts; unlike `TodoMarkers`, owns no marker text.
#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct TodoSummary {
    #[doc(hidden)]
    pub language: Option<TodoLanguage>,
    #[doc(hidden)]
    pub counts: Option<TodoCounts>,
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub enum PathTodoCounts {
    Recorded(Option<TodoSummary>),
    Absent,
    TooLarge,
    Unrecorded,
    Unextracted,
    Missing,
    Changed,
}

impl From<PathTodos> for PathTodoCounts {
    fn from(todos: PathTodos) -> Self {
        match todos {
            PathTodos::Absent => Self::Absent,
            PathTodos::TooLarge => Self::TooLarge,
            PathTodos::Unrecorded => Self::Unrecorded,
            PathTodos::Unextracted => Self::Unextracted,
            PathTodos::Missing => Self::Missing,
            PathTodos::Changed => Self::Changed,
            PathTodos::Recorded(todos) => Self::Recorded(todos.map(|todos| {
                TodoSummary {
                    language: TodoLanguage::from_name(&todos.language)
                        .filter(|language| language.name() == todos.language),
                    counts: todos.items.as_deref().map(TodoCounts::of),
                }
            })),
        }
    }
}

/// What a file's record says about its markers. Most files have none, so only
/// one with markers has an allocation for its counts.
#[derive(Debug)]
enum KeptCounts {
    /// The record holds nothing about markers.
    NotRecorded,
    /// The content is not text the count reads.
    NotText(Option<TodoLanguage>),
    NoMarkers(Option<TodoLanguage>),
    Markers(Option<TodoLanguage>, Box<TodoCounts>),
}

/// One file of a [`TodoCountMemo`]: its path, and the counts of the record
/// with this key.
#[derive(Debug)]
pub(super) struct TodoEntry {
    path: PathName,
    key: RecordKey,
    counts: KeptCounts,
}

impl TodoEntry {
    pub(super) fn new(path: PathName, key: RecordKey, summary: Option<&TodoSummary>) -> Self {
        let counts = match summary {
            None => KeptCounts::NotRecorded,
            Some(TodoSummary { language, counts }) => match counts {
                None => KeptCounts::NotText(*language),
                Some(counts) if *counts == TodoCounts::default() => {
                    KeptCounts::NoMarkers(*language)
                }
                Some(counts) => KeptCounts::Markers(*language, Box::new(counts.clone())),
            },
        };
        Self { path, key, counts }
    }

    fn counts(&self) -> PathTodoCounts {
        let summary = |language: &Option<TodoLanguage>, counts| {
            Some(TodoSummary {
                language: *language,
                counts,
            })
        };
        PathTodoCounts::Recorded(match &self.counts {
            KeptCounts::NotRecorded => None,
            KeptCounts::NotText(language) => summary(language, None),
            KeptCounts::NoMarkers(language) => summary(language, Some(TodoCounts::default())),
            KeptCounts::Markers(language, counts) => {
                summary(language, Some(TodoCounts::clone(counts)))
            }
        })
    }
}

/// One entry per path, replaced on edits and reused across publications by
/// record key. Limits bound both entry overhead and unusually long paths.
#[derive(Default)]
pub(super) struct TodoCountMemo {
    /// Sorted by path.
    entries: Vec<TodoEntry>,
    path_bytes: usize,
}

impl TodoCountMemo {
    pub(super) const MAX_ENTRIES: usize = 16_384;
    pub(super) const MAX_PATH_BYTES: usize = 1_048_576;

    #[cfg(any(test, all(feature = "test-support", target_os = "linux")))]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn path_bytes(&self) -> usize {
        self.path_bytes
    }

    #[cfg(test)]
    pub(super) fn names(&self) -> impl Iterator<Item = &PathName> {
        self.entries.iter().map(|entry| &entry.path)
    }

    fn position(&self, path: &[u8]) -> Option<usize> {
        self.entries
            .binary_search_by(|entry| (*entry.path).cmp(path))
            .ok()
    }

    /// The counts of each of `paths` kept under its key in `keys`.
    pub(super) fn get_all(
        &self,
        paths: &[Vec<u8>],
        keys: &[Option<RecordKey>],
    ) -> Vec<Option<PathTodoCounts>> {
        // Callers ask for a checkout's files in path order, so the next path
        // is most often the next entry.
        let mut next = 0;
        paths
            .iter()
            .zip(keys)
            .map(|(path, key)| {
                let key = key.as_ref()?;
                let position = match self.entries.get(next) {
                    Some(entry) if entry.path == *path => next,
                    _ => self.position(path)?,
                };
                next = position + 1;
                let entry = &self.entries[position];
                (entry.key == *key).then(|| entry.counts())
            })
            .collect()
    }

    pub(super) fn insert_all(&mut self, mut found: Vec<TodoEntry>) {
        found.retain(|entry| entry.path.len() <= Self::MAX_PATH_BYTES);
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found.dedup_by(|a, b| a.path == b.path);
        let mut added = Vec::new();
        for entry in found {
            if let Some(position) = self.position(&entry.path) {
                self.entries[position] = entry;
                continue;
            }
            if self.entries.len() + added.len() == Self::MAX_ENTRIES
                || self.path_bytes + entry.path.len() > Self::MAX_PATH_BYTES
            {
                self.entries = Vec::new();
                added.clear();
                self.path_bytes = 0;
            }
            self.path_bytes += entry.path.len();
            added.push(entry);
        }
        if added.is_empty() {
            return;
        }
        self.entries.reserve_exact(added.len());
        self.entries.append(&mut added);
        // Two sorted runs, which the sort merges in one pass.
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }
}

impl aft_store::heap::HeapBytes for KeptCounts {
    fn heap_bytes(&self, _: &mut aft_store::heap::Seen) -> usize {
        match self {
            Self::NotRecorded | Self::NotText(_) | Self::NoMarkers(_) => 0,
            Self::Markers(_, counts) => size_of_val(&**counts),
        }
    }
}

aft_store::heap_bytes_of_fields!(TodoEntry { path, key, counts });
aft_store::heap_bytes_of_fields!(TodoCountMemo {
    entries,
    path_bytes
});
