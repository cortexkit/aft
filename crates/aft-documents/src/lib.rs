//! The text of Word, Excel, PowerPoint, OpenDocument, EPUB, email and PDF files.
//!
//! A reader turns the bytes of one file into a [`DocumentText`]: plain text whose
//! lines every tool shows and takes, and parts that say where each stretch of it
//! stands in the file. Readers get bytes from anywhere, so they run in a process of
//! their own and never open a file themselves.

mod cache;
mod edit;
mod error;
pub mod fold;
mod format;
pub(crate) mod html;
#[doc(hidden)]
pub mod list_storage;
mod normalize;
mod package;
pub mod passages;
pub mod process;
pub mod readers;
mod scans;
mod text;
#[doc(hidden)]
pub mod trigrams;
mod unsupported;

pub use aft_base::office_lock::lock_file_beside;
pub use edit::{EditAuthor, EditNote, EditRefusal, EditRequest, EditedDocument, FormulaRefusal};
pub use error::DocumentError;
pub use format::{Format, HEAD_BYTES};
pub const PICTURE_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub use normalize::nfc;
pub use process::DocumentReader;
pub use process::SCANS_SUPPORTED;
pub mod page_model;
pub use scans::{ScanCandidate, ScanSummary, SCAN_TEXT_WARNING};
pub use text::{DocumentText, Gap, GapKind, Locator, Part, PartKind, PartSource, TextBuilder};
pub use unsupported::{Conversion, UnsupportedProbe};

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
    if matches!(format, Format::Word | Format::Excel | Format::PowerPoint)
        && bytes.starts_with(crate::format::COMPOUND_MAGIC)
    {
        let compound = cfb::CompoundFile::open(std::io::Cursor::new(bytes));
        return Err(
            if compound.is_ok_and(|file| file.is_stream("/EncryptedPackage")) {
                DocumentError::Protected
            } else {
                DocumentError::Damaged {
                    what: "OOXML compound file".into(),
                }
            },
        );
    }
    match format {
        Format::Word => readers::word::read(bytes, limits),
        Format::PowerPoint => readers::slides::read(bytes, limits),
        Format::OpenText | Format::OpenPresentation => readers::odf::read(format, bytes, limits),
        Format::Epub => readers::epub::read(bytes, limits),
        Format::Excel | Format::OldExcel | Format::OpenSheet => {
            readers::sheets::read(format, bytes, limits)
        }
        Format::Email | Format::Mailbox => readers::mail::read(format, bytes, limits),
        Format::Pdf => readers::pdf::read(bytes, limits),
        // The document process must give up filesystem access before it inspects pictures.
        Format::Jpeg | Format::Png | Format::Webp | Format::Tiff => {
            Err(DocumentError::NotSupported)
        }
        #[cfg(target_os = "macos")]
        Format::Heic => Err(DocumentError::NotSupported),
        Format::Unsupported(probe) => Err(probe
            .identify(bytes)
            .map_or(DocumentError::NotSupported, |format| {
                DocumentError::NeedsConversion { format }
            })),
    }
}
