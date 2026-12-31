use crate::{DocumentError, DocumentText, Format, Limits};

pub fn read(
    _format: Format,
    _bytes: &[u8],
    _limits: &Limits,
) -> Result<DocumentText, DocumentError> {
    Err(DocumentError::NotSupported)
}
