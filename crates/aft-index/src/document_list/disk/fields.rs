use aft_base::native_stat::{FileIdentity, NativeStat};
use aft_documents::{Conversion, DocumentError, Format, UnsupportedProbe};

const FORMATS: &[Option<Format>] = &[
    None,
    Some(Format::Word),
    Some(Format::Excel),
    Some(Format::OldExcel),
    Some(Format::OpenSheet),
    Some(Format::OpenText),
    Some(Format::OpenPresentation),
    Some(Format::PowerPoint),
    Some(Format::Epub),
    Some(Format::Email),
    Some(Format::Mailbox),
    Some(Format::Pdf),
    Some(Format::Jpeg),
    Some(Format::Png),
    Some(Format::Webp),
    Some(Format::Tiff),
    #[cfg(target_os = "macos")]
    Some(Format::Heic),
    #[cfg(not(target_os = "macos"))]
    None,
    Some(Format::Unsupported(UnsupportedProbe::Compound)),
    Some(Format::Unsupported(UnsupportedProbe::RichText)),
    Some(Format::Unsupported(UnsupportedProbe::Pages)),
    Some(Format::Unsupported(UnsupportedProbe::Numbers)),
    Some(Format::Unsupported(UnsupportedProbe::Keynote)),
];

const CONVERSIONS: &[Conversion] = &[
    Conversion::Word,
    Conversion::PowerPoint,
    Conversion::RichText,
    Conversion::Pages,
    Conversion::Numbers,
    Conversion::Keynote,
];

pub(super) fn format(tag: u8) -> Option<Format> {
    FORMATS.get(usize::from(tag)).copied().flatten()
}

pub(super) fn format_tag(format: Format) -> Option<u8> {
    FORMATS
        .iter()
        .position(|known| *known == Some(format))
        .map(|tag| tag as u8)
}

pub(super) fn stamp_identity(kind: u8, id: [u8; 32]) -> Option<FileIdentity> {
    let first = u64::from_le_bytes(id[..8].try_into().ok()?);
    let second = u64::from_le_bytes(id[8..16].try_into().ok()?);
    let wide = u128::from_le_bytes(id[16..].try_into().ok()?);
    match kind {
        0 | 1 => Some(FileIdentity::Unix {
            dev: first,
            ino: second,
            birth: (kind == 1).then_some(wide),
        }),
        2 => Some(FileIdentity::Windows {
            volume: first,
            id: id[8..24].try_into().ok()?,
            creation: i64::from_le_bytes(id[24..].try_into().ok()?),
        }),
        3 | 4 => Some(FileIdentity::StrictOnly {
            volume: first,
            index: second,
            birth: (kind == 4).then_some(wide),
        }),
        _ => None,
    }
}

pub(super) fn write_stamp_identity(stamp: &NativeStat, bytes: &mut [u8]) -> u8 {
    match stamp.identity {
        FileIdentity::Unix { dev, ino, birth } => {
            bytes[..8].copy_from_slice(&dev.to_le_bytes());
            bytes[8..16].copy_from_slice(&ino.to_le_bytes());
            bytes[16..].copy_from_slice(&birth.unwrap_or_default().to_le_bytes());
            u8::from(birth.is_some())
        }
        FileIdentity::Windows {
            volume,
            id,
            creation,
        } => {
            bytes[..8].copy_from_slice(&volume.to_le_bytes());
            bytes[8..24].copy_from_slice(&id);
            bytes[24..].copy_from_slice(&creation.to_le_bytes());
            2
        }
        FileIdentity::StrictOnly {
            volume,
            index,
            birth,
        } => {
            bytes[..8].copy_from_slice(&volume.to_le_bytes());
            bytes[8..16].copy_from_slice(&index.to_le_bytes());
            bytes[16..].copy_from_slice(&birth.unwrap_or_default().to_le_bytes());
            3 + u8::from(birth.is_some())
        }
    }
}

pub(super) fn failure_text(failure: Option<&DocumentError>) -> &str {
    match failure {
        Some(DocumentError::Damaged { what } | DocumentError::ReaderEnded { what }) => what,
        _ => "",
    }
}

pub(super) fn failure_tag(failure: Option<&DocumentError>, text_at: u32) -> (u8, u64) {
    match failure {
        None => (0, 0),
        Some(DocumentError::Protected) => (1, 0),
        Some(DocumentError::Damaged { what }) => (2, text_range(text_at, what.len() as u32)),
        Some(DocumentError::FileTooLarge { limit }) => (3, *limit),
        Some(DocumentError::UnpacksTooLarge { limit }) => (4, *limit),
        Some(DocumentError::ReaderEnded { what }) => (5, text_range(text_at, what.len() as u32)),
        Some(DocumentError::NotSupported) => (6, 0),
        Some(DocumentError::NeedsConversion { format }) => {
            let index = CONVERSIONS
                .iter()
                .position(|value| value == format)
                .expect("known conversion");
            (7, index as u64)
        }
    }
}

fn text_range(at: u32, length: u32) -> u64 {
    u64::from(at) | (u64::from(length) << 32)
}

pub(super) fn error_text_range(arg: u64) -> (usize, usize) {
    (arg as u32 as usize, (arg >> 32) as usize)
}

pub(super) fn valid_failure(tag: u8, arg: u64, text: &[u8], cursor: &mut usize) -> Option<()> {
    match tag {
        0 | 1 | 6 if arg == 0 => Some(()),
        2 | 5 => {
            let (at, length) = error_text_range(arg);
            if at != *cursor {
                return None;
            }
            let end = at.checked_add(length)?;
            std::str::from_utf8(text.get(at..end)?).ok()?;
            *cursor = end;
            Some(())
        }
        3 | 4 => Some(()),
        7 if arg < CONVERSIONS.len() as u64 => Some(()),
        _ => None,
    }
}

pub(super) fn failure(tag: u8, arg: u64, text: &[u8]) -> Option<DocumentError> {
    let what = || {
        let (at, length) = error_text_range(arg);
        std::str::from_utf8(text.get(at..at.checked_add(length)?)?)
            .ok()
            .map(str::to_owned)
    };
    Some(match tag {
        0 => return None,
        1 => DocumentError::Protected,
        2 => DocumentError::Damaged { what: what()? },
        3 => DocumentError::FileTooLarge { limit: arg },
        4 => DocumentError::UnpacksTooLarge { limit: arg },
        5 => DocumentError::ReaderEnded { what: what()? },
        6 => DocumentError::NotSupported,
        7 => DocumentError::NeedsConversion {
            format: *CONVERSIONS.get(usize::try_from(arg).ok()?)?,
        },
        _ => return None,
    })
}
