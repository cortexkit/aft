//! The text of documents: Word, Excel, PowerPoint, EPUB, email and PDF files.
//!
//! A reader turns the bytes of one file into a [`DocumentText`]: plain text whose
//! lines every tool shows and takes, and parts that say where each stretch of it
//! stands in the file. Readers get bytes from anywhere, so they run in a process of
//! their own and never open a file themselves.

mod cache;
mod error;
mod format;
mod package;
pub mod process;
pub mod readers;
mod text;

pub use error::DocumentError;
pub use format::{Format, HEAD_BYTES};
pub use process::DocumentReader;
pub use text::{DocumentText, Gap, GapKind, Locator, Part, PartKind, TextBuilder};

/// What one document may cost. A reader checks these while it works, not afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Limits {
    /// The file itself.
    pub file_bytes: u64,
    /// Everything that is unpacked from it, over all entries.
    pub unpacked_bytes: u64,
    pub text_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file_bytes: 64 << 20,
            unpacked_bytes: 256 << 20,
            text_bytes: 32 << 20,
        }
    }
}

/// Read the text of a document. `format` comes from [`Format::detect`].
pub fn read(format: Format, bytes: &[u8], limits: &Limits) -> Result<DocumentText, DocumentError> {
    if bytes.len() as u64 > limits.file_bytes {
        return Err(DocumentError::FileTooLarge {
            limit: limits.file_bytes,
        });
    }
    match format {
        Format::Word => readers::word::read(bytes, limits),
        Format::PowerPoint => readers::slides::read(bytes, limits),
        Format::Epub => readers::epub::read(bytes, limits),
        Format::Excel | Format::OldExcel | Format::OpenSheet => {
            readers::sheets::read(format, bytes, limits)
        }
        Format::Email | Format::Mailbox => readers::mail::read(format, bytes, limits),
        Format::Pdf => readers::pdf::read(bytes, limits),
    }
}
