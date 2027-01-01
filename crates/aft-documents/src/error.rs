use serde::{Deserialize, Serialize};

/// Why a document has no text. The words are what an agent reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum DocumentError {
    /// It opens only with a password.
    Protected,
    /// `what` is for the log. It names no content of the file.
    Damaged {
        what: String,
    },
    FileTooLarge {
        limit: u64,
    },
    /// Its packed content unpacks to more than AFT takes.
    UnpacksTooLarge {
        limit: u64,
    },
    /// The reader ran out of time or memory, or ended early.
    ReaderEnded {
        what: String,
    },
    /// The reader doesn't support this variant of the format.
    NotSupported,
    NeedsConversion {
        format: crate::Conversion,
    },
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protected => {
                out.write_str("The file is protected with a password, so AFT can't read its text.")
            }
            Self::Damaged { .. } => {
                out.write_str("The file is damaged or incomplete, so AFT can't read its text.")
            }
            Self::FileTooLarge { limit } => write!(
                out,
                "The file is larger than {} MB, so AFT doesn't read its text.",
                limit >> 20
            ),
            Self::UnpacksTooLarge { limit } => write!(
                out,
                "The file unpacks to more than {} MB, so AFT doesn't read its text.",
                limit >> 20
            ),
            Self::ReaderEnded { .. } => {
                out.write_str("AFT couldn't read this file's text within its limits.")
            }
            Self::NotSupported => out.write_str("AFT can't read the text of this kind of file."),
            Self::NeedsConversion { format } => out.write_str(format.advice()),
        }
    }
}

impl std::error::Error for DocumentError {}
