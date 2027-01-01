use std::path::Path;

use serde::{Deserialize, Serialize};

/// How many bytes of a file [`Format::detect`] needs.
pub const HEAD_BYTES: usize = 1024;
pub(crate) const COMPOUND_MAGIC: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Word,
    Excel,
    /// `.xls`, the binary format before 2007.
    OldExcel,
    OpenSheet,
    OpenText,
    OpenPresentation,
    PowerPoint,
    Epub,
    Email,
    Mailbox,
    Pdf,
    Jpeg,
    Png,
    Webp,
    Tiff,
    /// Signature probes for explicitly named files, never candidates for search.
    Unsupported(crate::UnsupportedProbe),
}

impl Format {
    /// An ending can nominate a document for discovery but does not prove its format.
    pub fn from_extension(ending: &str) -> Option<Self> {
        Self::candidate_extension(ending, false)
    }

    pub fn candidate_extension(ending: &str, scans: bool) -> Option<Self> {
        let lower;
        let ending = if ending.bytes().any(|byte| byte.is_ascii_uppercase()) {
            lower = ending.to_ascii_lowercase();
            &lower
        } else {
            ending
        };
        let pictures = scans && crate::SCANS_SUPPORTED;
        match ending {
            "docx" | "docm" | "dotx" => Some(Self::Word),
            "xlsx" | "xlsm" | "xltx" => Some(Self::Excel),
            "xls" => Some(Self::OldExcel),
            "ods" => Some(Self::OpenSheet),
            "odt" | "ott" => Some(Self::OpenText),
            "odp" | "otp" => Some(Self::OpenPresentation),
            "pptx" | "pptm" | "ppsx" => Some(Self::PowerPoint),
            "epub" => Some(Self::Epub),
            "eml" => Some(Self::Email),
            "mbox" => Some(Self::Mailbox),
            "pdf" => Some(Self::Pdf),
            "jpg" | "jpeg" if pictures => Some(Self::Jpeg),
            "png" if pictures => Some(Self::Png),
            "webp" if pictures => Some(Self::Webp),
            "tif" | "tiff" if pictures => Some(Self::Tiff),
            _ => None,
        }
    }

    pub fn from_name(name: &Path) -> Option<Self> {
        Self::from_extension(name.extension()?.to_str()?)
    }

    pub fn candidate(name: &Path, scans: bool) -> Option<Self> {
        Self::candidate_extension(name.extension()?.to_str()?, scans)
    }

    /// The format of a file by its name and its first bytes. A PDF or a ZIP with
    /// the standard OpenDocument mimetype header can identify itself by content.
    pub fn detect(name: &Path, head: &[u8]) -> Option<Self> {
        Self::detect_candidate(name, head, false)
    }

    pub fn detect_candidate(name: &Path, head: &[u8], scans: bool) -> Option<Self> {
        if head.starts_with(b"%PDF-") {
            return Some(Self::Pdf);
        }
        if let Some(format) = open_document_header(head) {
            return Some(format);
        }
        let format = Self::candidate(name, scans)?;
        let zip = head.starts_with(b"PK\x03\x04");
        // Encrypted Office Open XML uses a compound file, not ZIP. Its directory
        // can be past the header read here, so `read` checks the stream itself.
        let compound = head.starts_with(COMPOUND_MAGIC);
        let signature_matches = match format {
            Self::Word | Self::Excel | Self::PowerPoint => zip || compound,
            Self::OpenSheet | Self::OpenText | Self::OpenPresentation | Self::Epub => zip,
            Self::OldExcel => compound || bare_biff(head),
            Self::Email => is_header(email_headers(head)),
            Self::Mailbox => head.starts_with(b"From "),
            Self::Jpeg => head.starts_with(b"\xff\xd8\xff"),
            Self::Png => head.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Webp => matches!(
                head,
                [
                    b'R',
                    b'I',
                    b'F',
                    b'F',
                    _,
                    _,
                    _,
                    _,
                    b'W',
                    b'E',
                    b'B',
                    b'P',
                    ..
                ]
            ),
            Self::Tiff => [b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"]
                .iter()
                .any(|magic| head.starts_with(*magic)),
            Self::Pdf | Self::Unsupported(_) => false,
        };
        signature_matches.then_some(format)
    }

    /// The version of what a reader puts out. A higher one makes AFT read a file
    /// again whose text it has kept.
    pub fn version(self) -> u32 {
        match self {
            Self::OpenText | Self::OpenPresentation => 1,
            Self::Word => 4,
            _ => 3,
        }
    }

    /// "an Excel file", for a sentence.
    pub fn with_article(self) -> &'static str {
        match self {
            Self::Word => "a Word file",
            Self::Excel | Self::OldExcel => "an Excel file",
            Self::OpenSheet => "an OpenDocument spreadsheet",
            Self::OpenText => "an OpenDocument text file",
            Self::OpenPresentation => "an OpenDocument presentation",
            Self::PowerPoint => "a PowerPoint file",
            Self::Epub => "an EPUB book",
            Self::Email => "an email",
            Self::Mailbox => "a mailbox file",
            Self::Pdf => "a PDF",
            Self::Jpeg | Self::Png | Self::Webp | Self::Tiff => "a picture",
            Self::Unsupported(_) => "an unsupported file",
        }
    }

    pub fn is_mail(self) -> bool {
        matches!(self, Self::Email | Self::Mailbox)
    }

    pub fn is_picture(self) -> bool {
        matches!(self, Self::Jpeg | Self::Png | Self::Webp | Self::Tiff)
    }

    pub fn supports_scans(self) -> bool {
        self == Self::Pdf || self.is_picture()
    }

    pub fn file_limit(self) -> u64 {
        if self.is_picture() {
            crate::PICTURE_FILE_BYTES
        } else {
            crate::Limits::default().file_bytes
        }
    }
}

pub(crate) fn open_document_mimetype(bytes: &[u8]) -> Option<Format> {
    match bytes.strip_prefix(b"application/vnd.oasis.opendocument.")? {
        b"text" | b"text-template" => Some(Format::OpenText),
        b"presentation" | b"presentation-template" => Some(Format::OpenPresentation),
        _ => None,
    }
}

fn open_document_header(head: &[u8]) -> Option<Format> {
    // ODF stores `mimetype` first, uncompressed and without an extra field.
    // This is only a probe; the reader checks the central directory and parts.
    let header = head.get(..30)?;
    if !header.starts_with(b"PK\x03\x04")
        || header[6] & 0x09 != 0 // encrypted or using a data descriptor
        || header[8..10] != [0, 0]
        || header[26..30] != [8, 0, 0, 0]
        || head.get(30..38)? != b"mimetype"
    {
        return None;
    }
    let length = usize::try_from(u32::from_le_bytes(header[18..22].try_into().ok()?)).ok()?;
    if header[18..22] != header[22..26] {
        return None;
    }
    open_document_mimetype(head.get(38..38usize.checked_add(length)?)?)
}

/// Some exports keep the envelope line before an otherwise standalone message.
pub(crate) fn email_headers(bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(b"From ") {
        bytes
            .splitn(2, |&byte| byte == b'\n')
            .nth(1)
            .unwrap_or_default()
    } else {
        bytes
    }
}

/// Excel 2–4 files can be raw binary streams rather than compound documents.
pub(crate) fn bare_biff(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        [0x09, 0x00, 0x04, 0x00, 0x00, 0x00, _, 0x00, ..]
            | [0x09, 0x02 | 0x04, 0x06, 0x00, 0x00, 0x00, _, 0x00, ..]
    )
}

/// An email begins with a header field: a name without spaces, then a colon.
pub(crate) fn is_header(head: &[u8]) -> bool {
    let line = head
        .split(|&byte| matches!(byte, b'\r' | b'\n'))
        .next()
        .unwrap_or(head);
    line.iter()
        .position(|byte| *byte == b':')
        .is_some_and(|colon| colon > 0 && line[..colon].iter().all(u8::is_ascii_graphic))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_needs_the_name_and_the_first_bytes() {
        let detect = |name: &str, head: &[u8]| Format::detect(Path::new(name), head);
        let zip = b"PK\x03\x04rest".as_slice();
        assert_eq!(detect("Budget.XLSX", zip), Some(Format::Excel));
        assert_eq!(detect("letter.docx", zip), Some(Format::Word));
        assert_eq!(detect("letter.docx", b"plain text"), None);
        assert_eq!(detect("archive.zip", zip), None);
        assert_eq!(detect("without ending", b"%PDF-1.7\n"), Some(Format::Pdf));
        assert_eq!(
            detect("note.eml", b"Received: from host\r\nTo: x\r\n"),
            Some(Format::Email)
        );
        assert_eq!(detect("note.eml", b"no header here: at all"), None);
        assert_eq!(
            detect("all.mbox", b"From a@example.com Mon"),
            Some(Format::Mailbox)
        );
    }
}
