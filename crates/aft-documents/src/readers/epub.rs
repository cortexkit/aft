use crate::{DocumentError, DocumentText, Limits};

pub fn read(_bytes: &[u8], _limits: &Limits) -> Result<DocumentText, DocumentError> {
    Err(DocumentError::NotSupported)
}
