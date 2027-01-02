use std::path::Path;

use super::{document_limit, relative_path, DocumentList};

pub(super) fn load(cache: &Path, root: &Path) -> Option<DocumentList> {
    #[cfg(feature = "test-support")]
    let profile = std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some();
    #[cfg(feature = "test-support")]
    let started = std::time::Instant::now();
    let payload = aft_documents::list_storage::load(cache, root)?;
    #[cfg(feature = "test-support")]
    let loaded = std::time::Instant::now();
    let list: DocumentList = serde_json::from_slice(&payload).ok()?;
    let list = (list.entries.len() <= document_limit()
        && list.entries.keys().all(|path| relative_path(path)))
    .then_some(list);
    #[cfg(feature = "test-support")]
    if profile {
        eprintln!(
            "document_phase list_bytes={} list_read_ms={:.3} list_parse_ms={:.3}",
            payload.len(),
            loaded.duration_since(started).as_secs_f64() * 1000.0,
            loaded.elapsed().as_secs_f64() * 1000.0
        );
    }
    list
}
