use std::path::Path;

use content_inspector::ContentType;

use crate::error::AftError;

/// A text writer may replace only UTF-8 text, including an empty placeholder.
pub fn require_text(path: &Path, bytes: &[u8]) -> Result<(), AftError> {
    let Some((kind, encoding)) = classify(path, bytes) else {
        return Ok(());
    };
    Err(AftError::NotATextFile {
        path: path.display().to_string(),
        kind,
        encoding,
    })
}

pub fn refusal(error: &std::io::Error) -> Option<&AftError> {
    error
        .get_ref()?
        .downcast_ref::<AftError>()
        .filter(|error| matches!(error, AftError::NotATextFile { .. }))
}

fn classify(path: &Path, bytes: &[u8]) -> Option<(&'static str, bool)> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.starts_with(b"%PDF") {
        return Some(("PDF", false));
    }
    if picture_signature(bytes) {
        return Some(("picture", false));
    }
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let ending = match extension.to_ascii_lowercase().as_str() {
        "pdf" => Some("PDF"),
        "doc" | "docx" | "docm" | "dot" | "dotx" | "dotm" => Some("Word"),
        "xls" | "xlsx" | "xlsm" | "xlsb" | "xlt" | "xltx" | "xltm" => Some("Excel"),
        "ppt" | "pptx" | "pptm" | "pps" | "ppsx" | "ppsm" | "pot" | "potx" | "potm" => {
            Some("PowerPoint")
        }
        "epub" => Some("EPUB"),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "tif" | "tiff" | "bmp" | "ico" | "heic"
        | "avif" => Some("picture"),
        "zip" => Some("ZIP"),
        _ => None,
    };
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Some((zip_kind(bytes, ending), false));
    }
    match content_inspector::inspect(bytes) {
        ContentType::UTF_16LE | ContentType::UTF_16BE => Some(("UTF-16", true)),
        ContentType::UTF_32LE | ContentType::UTF_32BE => Some(("UTF-32", true)),
        ContentType::BINARY if ending.is_none() && looks_like_bomless_utf16(bytes) => {
            Some(("UTF-16", true))
        }
        ContentType::BINARY => Some((ending.unwrap_or("binary"), false)),
        _ if std::str::from_utf8(bytes).is_err() => Some(match ending {
            Some(kind) => (kind, false),
            None if looks_like_legacy_text(bytes) => ("Latin-1 or another legacy encoding", true),
            None => ("binary", false),
        }),
        _ => None,
    }
}

fn picture_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || bytes.starts_with(b"II\x2a\0")
        || bytes.starts_with(b"MM\0\x2a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

fn zip_kind(bytes: &[u8], ending: Option<&'static str>) -> &'static str {
    // The local header exposes the member name without opening the archive.
    // EPUB puts its uncompressed mimetype first. An Office part may be first;
    // if it isn't, the extension can distinguish it from an ordinary ZIP.
    if bytes.starts_with(b"PK\x03\x04") {
        if let Some(fields) = bytes.get(26..30) {
            let name_len = usize::from(u16::from_le_bytes([fields[0], fields[1]]));
            let extra_len = usize::from(u16::from_le_bytes([fields[2], fields[3]]));
            if let Some(name) = bytes.get(30..30 + name_len) {
                if name == b"mimetype"
                    && bytes[8..10] == [0, 0]
                    && bytes[30 + name_len..]
                        .get(extra_len..)
                        .is_some_and(|body| body.starts_with(b"application/epub+zip"))
                {
                    return "EPUB";
                }
                for (prefix, kind) in [
                    (b"word/".as_slice(), "Word"),
                    (b"xl/", "Excel"),
                    (b"ppt/", "PowerPoint"),
                ] {
                    if name.starts_with(prefix) {
                        return kind;
                    }
                }
            }
        }
    }
    match ending {
        Some(kind @ ("Word" | "Excel" | "PowerPoint" | "EPUB")) => kind,
        _ => "ZIP",
    }
}

fn looks_like_bomless_utf16(bytes: &[u8]) -> bool {
    // Alternating NULs and mostly ASCII text are evidence of UTF-16 without a byte-order mark.
    // If the evidence is absent, keep the ordinary binary refusal.
    let prefix = &bytes[..bytes.len().min(1024)];
    prefix.len() >= 4
        && [0, 1].into_iter().any(|zero| {
            let mut pairs = prefix.chunks_exact(2);
            let mut ascii = 0;
            let count = pairs.len();
            pairs.all(|pair| {
                let ch = pair[1 - zero];
                ascii += usize::from(ch.is_ascii_graphic() || ch.is_ascii_whitespace());
                pair[zero] == 0 && (ch.is_ascii_graphic() || ch.is_ascii_whitespace() || ch >= 0xa0)
            }) && ascii * 2 >= count
        })
}

fn looks_like_legacy_text(bytes: &[u8]) -> bool {
    // The UTF-8 error cannot identify a legacy encoding. Only name Latin-1
    // as a possibility when the bytes look like text rather than binary data.
    // Windows puts the euro sign and dashes at 0x80 to 0x9f.
    bytes
        .iter()
        .all(|&b| b.is_ascii_graphic() || b.is_ascii_whitespace() || b >= 0x80)
}
