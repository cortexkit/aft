//! Code meaning search leaves files to the document plane once that plane can
//! serve them. While the document plane checks for a suitable model, note text
//! stays out of backend requests.

pub(super) fn is_note(path: &[u8]) -> bool {
    super::vectors::native_path(path).is_some_and(|path| crate::document_plane::is_note(&path))
}
