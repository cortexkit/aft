use std::path::Path;

use super::{document_limit, relative_path, DocumentList};

pub(super) fn load(cache: &Path, root: &Path) -> Option<DocumentList> {
    let payload = aft_documents::list_storage::load(cache, root)?;
    let list: DocumentList = serde_json::from_slice(&payload).ok()?;
    (list.entries.len() <= document_limit() && list.entries.keys().all(|path| relative_path(path)))
        .then_some(list)
}
