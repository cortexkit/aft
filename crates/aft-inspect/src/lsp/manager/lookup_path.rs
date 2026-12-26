//! The path under which the manager keeps a file's report and open document.

use super::*;

/// Where `path` leads now, in the one form that the stores are keyed by.
/// Asks the filesystem every time, because a link can be moved.
pub(super) fn normalize_lookup_path(path: &Path) -> PathBuf {
    #[cfg(test)]
    LOOKUPS.with(|lookups| lookups.set(lookups.get() + 1));
    // Normalized like every other LSP-subsystem path (see canonicalize_for_lsp):
    // store keys and lookups must share one canonical form or Windows verbatim
    // spellings silently miss.
    std::fs::canonicalize(path)
        .map(|canonical| crate::path_identity::normalize_path(&canonical))
        .unwrap_or_else(|_| path.to_path_buf())
}

impl LspManager {
    /// The path under which a report for `file` is kept, as its name leads now.
    pub(crate) fn report_path(&self, file: &Path) -> PathBuf {
        normalize_lookup_path(file)
    }

    /// [`Self::diagnostic_epoch`] of the report kept under `report_path`,
    /// without asking the filesystem. The caller has to look again where the
    /// file's name leads before it takes that report for the file's.
    pub(crate) fn diagnostic_epoch_at(&self, key: &ServerKey, report_path: &Path) -> Option<u64> {
        self.diagnostics
            .report_for_server_file(key, report_path)
            .map(|entry| entry.epoch)
    }
}

#[cfg(test)]
thread_local! {
    static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How often this thread asked the filesystem where a file's name leads.
#[cfg(all(test, unix))]
pub(crate) fn lookups_for_test() -> usize {
    LOOKUPS.with(std::cell::Cell::get)
}

#[cfg(all(test, unix))]
#[path = "push_wait_tests.rs"]
mod push_wait_tests;
