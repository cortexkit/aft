mod binary;
mod fields;
#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;

use aft_base::native_stat::NativeStat;
use aft_documents::list_storage::{self, Publication, Version};

use super::{document_limit, relative_path, DocumentIdentity, DocumentList};
use binary::{Binary, Record, Row};

pub(super) fn load(cache: &Path, root: &Path) -> Option<DocumentList> {
    let binary = open(cache, root)?;
    let entries = binary
        .records()
        .map(|record| Some((record.path()?.to_path_buf(), record.owned())))
        .collect::<Option<_>>()?;
    Some(DocumentList { entries })
}

pub(super) fn encode(list: &DocumentList, out: &mut Vec<u8>) -> io::Result<()> {
    binary::encode(
        list.entries
            .iter()
            .map(|(path, entry)| Row::Owned(path, entry)),
        out,
    )
}

/// A checked immutable list. Looking up one path neither allocates a path nor
/// decodes the filters or identities of other paths.
#[derive(Default)]
pub struct DocumentSnapshot(Option<Binary>);

impl DocumentSnapshot {
    pub fn load(cache: &Path, root: &Path) -> Self {
        Self(open(cache, root))
    }

    pub(crate) fn entry(&self, relative: &Path) -> Option<Record<'_>> {
        self.0.as_ref()?.entry(relative)
    }

    pub fn known(&self, relative: &Path, stat: &NativeStat) -> Option<DocumentIdentity> {
        let record = self.entry(relative)?;
        record.matches(stat).then(|| record.identity(false))
    }

    pub(crate) fn publish_updates(
        &self,
        cache: &Path,
        root: &Path,
        changes: &DocumentList,
    ) -> io::Result<()> {
        if changes.len() == 0 {
            return Ok(());
        }
        let Some(saved) = &self.0 else {
            return changes.publish(cache, root);
        };
        Publication::reserve(cache, root)
            .publish(|output| binary::encode(saved.with_updates(changes, document_limit()), output))
    }
}

fn open(cache: &Path, root: &Path) -> Option<Binary> {
    #[cfg(feature = "test-support")]
    let profile = std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some();
    #[cfg(feature = "test-support")]
    let started = std::time::Instant::now();
    // Reserve before reading format 3, so a migration cannot replace a newer
    // checkpoint that finishes while the old list is being decoded.
    let publication = Publication::reserve(cache, root);
    let saved = list_storage::load(cache, root)?;
    #[cfg(feature = "test-support")]
    let loaded = std::time::Instant::now();
    #[cfg(feature = "test-support")]
    let size = saved.bytes.len();
    let max_count = document_limit();
    let binary = if saved.version == Version::Binary {
        Binary::parse(saved.bytes, max_count)
    } else {
        let list: DocumentList = serde_json::from_slice(&saved.bytes).ok()?;
        if list.entries.len() > max_count || !list.entries.keys().all(|path| relative_path(path)) {
            return None;
        }
        let mut bytes = Vec::new();
        encode(&list, &mut bytes).ok()?;
        let _ = publication.publish(|output| {
            output.extend_from_slice(&bytes);
            Ok(())
        });
        Binary::parse(bytes, max_count)
    };
    #[cfg(feature = "test-support")]
    if profile {
        eprintln!(
            "document_phase list_bytes={size} list_read_ms={:.3} list_parse_ms={:.3}",
            loaded.duration_since(started).as_secs_f64() * 1000.0,
            loaded.elapsed().as_secs_f64() * 1000.0
        );
    }
    binary
}
