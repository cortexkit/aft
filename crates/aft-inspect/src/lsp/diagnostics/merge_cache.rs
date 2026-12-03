use std::collections::HashMap;
use std::mem::size_of;
use std::ops::Deref;
use std::path::PathBuf;

use super::{ServerKey, StoredDiagnostic};
use crate::memory::usize_to_u64;

type FileKey = (ServerKey, PathBuf);
type MergeEntries = HashMap<FileKey, Vec<StoredDiagnostic>>;

/// Count the copies of merge inputs as they change, not during a memory census.
#[derive(Default)]
pub(in crate::lsp) struct DiagnosticMergeCache {
    entries: MergeEntries,
    diagnostics: usize,
}

impl Deref for DiagnosticMergeCache {
    type Target = MergeEntries;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl DiagnosticMergeCache {
    pub(in crate::lsp) fn insert(&mut self, key: FileKey, value: Vec<StoredDiagnostic>) {
        self.diagnostics += value.len();
        if let Some(old) = self.entries.insert(key, value) {
            self.diagnostics -= old.len();
        }
    }

    pub(in crate::lsp) fn remove(&mut self, key: &FileKey) -> Option<Vec<StoredDiagnostic>> {
        let old = self.entries.remove(key)?;
        self.diagnostics -= old.len();
        Some(old)
    }

    pub(in crate::lsp) fn retain(
        &mut self,
        mut keep: impl FnMut(&FileKey, &[StoredDiagnostic]) -> bool,
    ) {
        self.entries.retain(|key, value| {
            let keep = keep(key, value);
            if !keep {
                self.diagnostics -= value.len();
            }
            keep
        });
    }

    pub(in crate::lsp) fn bytes(&self) -> u64 {
        usize_to_u64(
            self.entries
                .len()
                .saturating_mul(size_of::<(FileKey, Vec<StoredDiagnostic>)>()),
        )
        .saturating_add(usize_to_u64(
            self.diagnostics
                .saturating_mul(size_of::<StoredDiagnostic>()),
        ))
    }
}
