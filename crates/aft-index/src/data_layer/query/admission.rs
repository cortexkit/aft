use super::{BTreeSet, FileSlice, SliceReader, SliceSource};
use std::cell::Cell;
use std::sync::Arc;

/// A request's path admission over an otherwise unchanged graph publication.
#[doc(hidden)]
pub struct AdmittedSlices<S, F> {
    inner: S,
    admit: Option<F>,
    admitted_count: Cell<Option<usize>>,
}

impl<S: SliceSource> SliceReader<S> {
    #[doc(hidden)]
    pub fn with_path_admission<F: Fn(&str) -> bool>(
        self,
        admit: Option<F>,
    ) -> SliceReader<AdmittedSlices<S, F>> {
        SliceReader::new(
            AdmittedSlices {
                inner: self.source,
                admit,
                admitted_count: Cell::new(None),
            },
            self.project_root,
            self.project_key,
        )
    }
}

impl<S, F> SliceReader<AdmittedSlices<S, F>> {
    /// Use the already computed aggregate for this checkout view and policy.
    #[doc(hidden)]
    pub fn set_admitted_file_count(&self, count: usize) {
        self.source.admitted_count.set(Some(count));
    }
}

impl<S: SliceSource, F> SliceReader<AdmittedSlices<S, F>> {
    /// How many files the graph holds, before the request's admission.
    #[doc(hidden)]
    pub fn unadmitted_file_count(&self) -> usize {
        self.source.inner.indexed_file_count()
    }
}

impl<S: SliceSource> SliceReader<S> {
    /// Every file the graph holds, in path order.
    #[doc(hidden)]
    pub fn member_files(&self) -> Vec<String> {
        self.source.files()
    }
}

impl<S: SliceSource, F> aft_store::heap::HeapBytes for AdmittedSlices<S, F> {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        self.inner.heap_bytes(seen)
    }
}

impl<S: SliceSource, F: Fn(&str) -> bool> SliceSource for AdmittedSlices<S, F> {
    fn admits_file(&self, path: &str) -> bool {
        self.inner.admits_file(path) && self.admit.as_ref().is_none_or(|admit| admit(path))
    }

    fn restricts_paths(&self) -> bool {
        self.admit.is_some() || self.inner.restricts_paths()
    }

    fn slice(&self, path: &str) -> Option<Arc<FileSlice>> {
        self.admits_file(path)
            .then(|| self.inner.slice(path))
            .flatten()
    }

    fn caller_files(&self, target_file: &str, target_symbol: &str) -> BTreeSet<String> {
        self.inner.caller_files(target_file, target_symbol)
    }

    fn files_with_ref_name(&self, short_name: &str) -> BTreeSet<String> {
        self.inner.files_with_ref_name(short_name)
    }

    fn files_with_symbol_name(&self, name: &str) -> BTreeSet<String> {
        self.inner.files_with_symbol_name(name)
    }

    fn files_of_language(&self, language: &str) -> BTreeSet<String> {
        self.inner.files_of_language(language)
    }

    fn files(&self) -> Vec<String> {
        let files = self.inner.files();
        if self.admit.is_none() {
            files
        } else {
            files
                .into_iter()
                .filter(|path| self.admits_file(path))
                .collect()
        }
    }

    fn indexed_file_count(&self) -> usize {
        self.admitted_count.get().unwrap_or_else(|| {
            if self.admit.is_none() {
                self.inner.indexed_file_count()
            } else {
                self.files().len()
            }
        })
    }
}
