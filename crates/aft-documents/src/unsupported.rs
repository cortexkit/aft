use std::io::{Cursor, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedProbe {
    Compound,
    RichText,
    Pages,
    Numbers,
    Keynote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conversion {
    Word,
    PowerPoint,
    RichText,
    Pages,
    Numbers,
    Keynote,
}

impl UnsupportedProbe {
    /// Nominate a file only after both its name and its outer signature agree.
    /// The document process checks the inner signature before offering advice.
    pub fn from_head(path: &Path, head: &[u8]) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("rtf") {
            return rich_text(head).then_some(Self::RichText);
        }
        if head.starts_with(crate::format::COMPOUND_MAGIC) {
            return matches!(extension.to_ascii_lowercase().as_str(), "doc" | "ppt")
                .then_some(Self::Compound);
        }
        if !head.starts_with(b"PK\x03\x04") {
            return None;
        }
        match extension.to_ascii_lowercase().as_str() {
            "pages" => Some(Self::Pages),
            "numbers" => Some(Self::Numbers),
            "key" => Some(Self::Keynote),
            _ => None,
        }
    }

    pub(crate) fn cache_key(self) -> &'static str {
        match self {
            Self::Compound => "old-office",
            Self::RichText => "rtf",
            Self::Pages => "pages",
            Self::Numbers => "numbers",
            Self::Keynote => "keynote",
        }
    }

    pub(crate) fn identify(self, bytes: &[u8]) -> Option<Conversion> {
        match self {
            Self::RichText => rich_text(bytes).then_some(Conversion::RichText),
            Self::Compound => {
                let file = cfb::CompoundFile::open(Cursor::new(bytes)).ok()?;
                match (
                    file.is_stream("/WordDocument"),
                    file.is_stream("/PowerPoint Document"),
                ) {
                    (true, false) => Some(Conversion::Word),
                    (false, true) => Some(Conversion::PowerPoint),
                    _ => None,
                }
            }
            Self::Pages | Self::Numbers | Self::Keynote => self.iwork(bytes),
        }
    }

    fn iwork(self, bytes: &[u8]) -> Option<Conversion> {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
        // Old iWork packages identify the app in XML; the root's namespace is
        // readable without loading the XML document, which may be very large.
        for (entry, marker, format) in [
            (
                "index.xml",
                b"http://developer.apple.com/namespaces/sl\"".as_slice(),
                Conversion::Pages,
            ),
            (
                "index.xml",
                b"http://developer.apple.com/namespaces/ls\"".as_slice(),
                Conversion::Numbers,
            ),
            (
                "index.apxl",
                b"http://developer.apple.com/namespaces/keynote2\"".as_slice(),
                Conversion::Keynote,
            ),
        ] {
            if entry_head(&mut zip, entry)
                .is_some_and(|head| head.windows(marker.len()).any(|part| part == marker))
            {
                return Some(format);
            }
        }
        // Current iWork apps share a container. Confirm the iWork package
        // before using the ending to select the export instructions.
        if zip.index_for_name("Metadata/Properties.plist").is_some()
            && entry_head(&mut zip, "Index/Document.iwa").is_some_and(|head| {
                head.windows(6)
                    .any(|part| part == [0x12, 0x03, 0x01, 0x00, 0x05, 0x18])
            })
        {
            return match self {
                Self::Pages => Some(Conversion::Pages),
                Self::Numbers => Some(Conversion::Numbers),
                Self::Keynote => Some(Conversion::Keynote),
                _ => None,
            };
        }
        None
    }
}

fn rich_text(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(b"{\\rtf")
        .and_then(|tail| tail.first())
        .is_some_and(u8::is_ascii_digit)
}

fn entry_head(zip: &mut zip::ZipArchive<Cursor<&[u8]>>, entry: &str) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    zip.by_name(entry)
        .ok()?
        .take(4096)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

impl Conversion {
    pub(crate) fn advice(self) -> &'static str {
        match self {
            Self::Word => "An old Word document (.doc). AFT can't read it; convert it to .docx with `soffice --headless --convert-to docx file.doc` or, on macOS, `textutil -convert docx file.doc`.",
            Self::PowerPoint => "An old PowerPoint presentation (.ppt). AFT can't read it; convert it to .pptx with `soffice --headless --convert-to pptx file.ppt`.",
            Self::RichText => "A Rich Text Format (.rtf) document. AFT can't read it; convert it to .docx with `soffice --headless --convert-to docx file.rtf` or, on macOS, `textutil -convert docx file.rtf`.",
            Self::Pages => "An Apple Pages document (.pages). AFT can't read it; open it in Pages and export it as .docx.",
            Self::Numbers => "An Apple Numbers spreadsheet (.numbers). AFT can't read it; open it in Numbers and export it as .xlsx.",
            Self::Keynote => "An Apple Keynote presentation (.key). AFT can't read it; open it in Keynote and export it as .pptx.",
        }
    }
}
